# Work Item: Bug

> Historical review snapshot: the Docker Sandboxes runtime and its test
> obligations described below were removed by work item 0157. They do not
> describe current runtime choices or qualification requirements.

Title: Agent launch reliability across commands, runtimes and frontends
Issue: User-reported launch failures and requested full launch-path review

## Summary:

- Review the current working tree, including the in-progress project changes,
  for launch correctness across every built-in agent and supported interaction.
- Fix reproducible failures through shared production paths and record evidence
  separately from unsupported combinations and unavailable external validation.
- Initial failure: anchored settings access rejects macOS `/var` in an owned
  temporary settings root, failing before a runtime can start an agent.

## User Stories

### User Story 1:
As a: user

I want to:
Launch agents consistently from all supported commands and interfaces, with or
without a named project, and receive an actionable refusal for unsupported modes.

So I can:
Use workflows, setup and interactive sessions without discovering incompatible
launch behavior one command at a time.

## Implementation Details:

- Inventory command entry points and follow them through policy, image/auth
  preparation, options, runtime creation, execution, output drain and cleanup.
- Review Claude, Codex, OpenCode 1, OpenCode 2, Cursor, Copilot, Cline and
  Antigravity; Docker, Apple Containers, builtin and experimental Docker Sandboxes.
- Cover Default, primary-repository projects, project-owned setup, worktrees and
  queue/worker workspaces; ordinary settings, named profiles and native resume.
- Cover CLI interactive/unattended, TUI, API/web/remote daemon, squad and worker.
- Treat explicit refusals (for example project mounts on Docker Sandboxes) as
  contracts to verify, not as successful agent launches or missing features to
  enable by weakening security.
- Keep selected-source no-follow checks, mount authority, credential boundaries
  and the sole HostAgentPinger exception intact.

## Edge Case Considerations:

- Symlinked temporary/data-home ancestors versus guest-controlled links inside
  settings and profile trees; absent, invalid, oversized and inaccessible config.
- Auto/yolo/plan/read-only, ACP versus stdio, prompt delivery and additional dirs.
- Launch failures, nonzero exits, cancellation, retry/replacement, final output,
  resource ownership and cleanup after errors.
- Runtime and agent capability differences must refuse before side effects.

## Test Considerations:

- Use existing registered manifest suites and private fakes for launch contracts.
- Add cross-product tests at shared option/runtime boundaries and command-family
  journeys where caller decisions differ. Avoid claiming exhaustive native
  behavior from fake-runtime evidence.
- Record native/runtime/provider checks that cannot run without explicitly
  supplied resources or isolated credentials as outstanding evidence.

## Codebase Integration:

- Follow `aspec/architecture/design.md`, `security.md`, `uxui/cli.md`,
  `devops/testing.md` and `ci/gates.toml`.
- Preserve unrelated working-tree changes.

## Documentation

- Update existing user-facing agent/session and command documentation for any
  changed behavior. Keep this review's technical matrix and evidence here.

## Review scope and method

Reviewed the working tree as of 2026-12-04, including the existing project,
settings, audit and shared-session changes. This is a code-path review and
local contract qualification, not certification of every installed provider
binary or real VM. Unrelated in-progress edits remain in place.

The inventory starts at the command catalogue and follows every production
`runtime.build` / `run_with_frontend` call. Commands are grouped only where they
share the same implementation. The ordinary stdio lifecycle is
`engine/agent_runtime/session.rs`; ACP, durable automation, workflow recovery,
draft sync and attaching retain their specialized protocols.

### Findings and repairs

| Finding | Repair | Regression / evidence |
|---|---|---|
| Settings staging used ambient temporary paths. On macOS, descriptor-relative no-follow access encounters the `/var` alias and returns ENOTDIR before runtime creation. | Resolve the session's temporary parent before creating a private settings root. Keep selected files and guest-controlled descendants under no-follow checks. | Reproduced the reported failure before the fix; `engine::host_settings` covers all providers, private copies, trust, profile round-trip and an explicit temporary-parent alias. |
| Session configuration could receive an admitted root in its lexical alias spelling. | Read configuration from the canonical root already recorded by mount authority. | `data::config::sessions_resolve_admitted_root_aliases_before_reading_configuration`; an internal config symlink still fails. |
| Profile leases under aliased data-home ancestors returned noncanonical run paths to strict readers/copiers. | Normalize the validated, locked store root and boundary before creating runs. | `data::agent_profiles::symlinked_home_ancestor_is_allowed_above_the_private_store_boundary` now exercises launch-style writes, export and guest link refusal. |
| Authoring helpers used preview option builders, losing the final source-identity guard and session environment. | Use `resolve_agent_options` for all real helper launches, as chat, workflows and audits do. | `command::project::chat_exec::authoring_helpers_retain_mount_identity_until_runtime_creation` verifies identity and refuses a replaced root. |
| Chat and helpers always selected PTY frontend I/O, even for headless requests. Remote draft editing had the same issue. | Select I/O through `begin_agent_session(!non_interactive)`; drain and finish through the frontend lifecycle, including launch failure. | Authoring journeys record headless I/O selection; chat, audit and frontend journeys exercise their normal paths. |
| Ordinary chat ignored command cancellation; ACP chat did not race cancellation during startup or turns. | Use the shared stdio lifecycle; race ACP initialization/drive against cancellation; stop and reap; propagate nonzero cancellation status. Also check cancellation before runtime build for Default sessions. | Held fake-runtime regression covers stdio and ACP startup in both interaction modes, observing stop/remove before releasing the fake run process. |
| Chat, workflow steps, dynamic leaders and squad duplicated credential delivery selection; workflow/squad swallowed resolver errors. | All use `resolve_launch_credentials`, including helpers, exec prompt and audits. Preserve advisory near-expiry refresh and existing missing-credential policy. | Existing credential, workflow, squad and launch contract suites. This does not claim resolver errors caused the reported ENOTDIR. |
| Dynamic leaders could advance/restart after requesting stop but before the wait task finished. | Join the leader's wait task before returning its drive outcome and allowing workspace reuse. | Existing dynamic/workflow control contracts; actual daemon termination remains a boundary-tier obligation. |
| ACP teardown ran potentially blocking runtime stop commands on the async executor. | Offload backend cancellation in `AcpSession::shutdown` and runtime stopping in prompted ACP execution. | ACP session and command cancellation contracts. |

Test sandboxes now create canonical owned roots. Alias cases are constructed
explicitly, so a macOS system alias cannot cause unrelated suites to fail before
the behavior under test. A short private test parent is used for the validation
run to remain within Unix socket path limits.

### Command and lifecycle inventory

| Entry points / roles | Production route | Contracts to retain |
|---|---|---|
| `chat` | LaunchPolicy → project/worktree admission → image/auth/profile → AgentEngine → stdio runner or ACP/automation | Blank initial conversation, correct I/O, native resume identity, cancel before/during launch, exit and final output. |
| `exec prompt` (text and work-item input) | Same shared resolution and stdio runner; ACP first turn or durable automation when selected | Nonblank task before side effects, exactly-once initial prompt, provider lookup failure, exit classification and cancellation. |
| `init`, `ready`, `ready --refresh`, project setup create/edit/refresh journeys | Init/Ready preparation and `engine/agent/audit.rs` | Prepare-only starts no task; audit failures stop setup; project context reaches the review agent; interactive versus headless uses frontend I/O. |
| `new spec`, `new workflow`, `new skill`, `new agent`; `edit spec/workflow/skill/agent` | `launch_policy/agent_session`; remote spec uses the same builder plus DraftSync | Current directory/project authority, writable selected artifact, read-only references, correct I/O, cleanup and final sync. TOML/YAML variants share this route. |
| `exec workflow`: normal steps, parallel steps, failure handlers, merge-fix agents | `exec_workflow/factory.rs` / workflow engine; merge repair reuses the factory | Resolve every step's mode before running; preserve context and policy through retries; pinned mounts/images and per-step launch metadata; report wait failures. |
| Dynamic workflow leader and repair | `exec_workflow/dynamic.rs`, then ordinary workflow factory | Resolved leader agent/model, credentials, project/worktree authority, countdown/control decisions, stop and reap before advancing. |
| Squad evaluation leader/repair and generated workflows | `squad/evaluation.rs` → `engine/squad/launcher.rs`, then ExecWorkflowCommand | Unattended countdown behavior, deterministic identity, durable task assets, credential resolution and final verdict. Squad configuration/status commands do not themselves create an agent. |
| Queue pick/run and worker leased execution | Worker/queue admission → admitted project/image/workspace → normal prompt/workflow dispatch | Revision/image pins, granted environment only, cancellation and output/terminal relay; no second provider adapter. |
| `agents attach`, squad/command attach, resume existing terminal | Runtime attach / terminal relay; automation uses saved execution state | Detach does not kill the owned resource; profile ownership and writer fences remain enforced. These are not fresh option-building paths. |
| `agents kill`, clean/profile close | Runtime stop/remove and profile reconciliation | Stop/remove semantics follow runtime capability; failed absence proof retains profile state. |
| Config/view/list/status/auth/profile management, daemon startup, queue submission and project metadata commands | No task-agent launch of their own; may dispatch one of the paths above | Runtime-independent commands remain usable without a working runtime. The sole fixed-greeting HostAgentPinger exception is unchanged. |
| Workflow setup/teardown shell containers and image probes/builds | Container/background primitives | These execute setup commands, not coding agents; they still require mount/access authority and supported container capabilities. |

### Builtin agent and runtime matrix

The new `command::project::chat_exec::matrix` exercises each of the eight
agents against Docker, Apple Containers, builtin and SBX capabilities; Default,
primary-repository and project-owned setup; interactive/headless; stdio/ACP.
It checks supported resolution, explicit refusal, mount identity, private inputs,
project mounts, environment propagation and builtin launch settings. SBX project
refusals are checked at plan admission before the mode loop.

| Builtin agent | Container stdio, Default | Container stdio, named project | Container ACP, Default | SBX stdio, Default |
|---|---|---|---|---|
| Claude | Supported | Supported | Refused | Supported |
| Codex | Supported | Supported | Refused | Supported |
| Copilot | Supported | Supported | Refused | Supported |
| Antigravity | Supported | Supported | Refused | Supported |
| OpenCode 1 (`opencode`) | Supported | Refused | Supported | Supported |
| OpenCode 2 (`opencode-v2`) | Supported | Refused | Refused | Refused |
| Cursor | Supported | Refused | Refused | Refused |
| Cline | Supported | Refused | Supported | Supported |

“Container” includes Docker, Apple Containers and builtin. Named projects require
all directories and the system prompt to reach the provider; unsupported agents
are refused rather than launched with partial context. ACP projects and SBX
projects are refused. This table is option/admission support, not a live provider
login or model-availability guarantee.

Other mode dimensions are covered by existing policy and adapter tests: auto,
yolo, plan, read-only workspace, model and flags, prompt delivery, settings
profiles/native resume, overlays/skills and Docker socket access. These are
capability-dependent; the matrix does not bypass authorization for Cursor or
OpenCode 2, grant unsupported modes, or turn a writable mount into a plan mode.

| Runtime | Boundary inspected | Additional qualification required |
|---|---|---|
| Docker | Shared ContainerInstance argv, piped/PTY/ACP, pre-spawn mount recheck, environment/credential delivery, stop/remove | `boundary-docker`, provider/template conformance and signed Docker artifact smoke on a granted private daemon. |
| Apple Containers | Shared process bridge plus Apple runtime adapter and attach socket; mount recheck and readiness | `boundary-apple` and Apple artifact smoke on an eligible macOS host. |
| Builtin | Resolved per-launch settings, imported image identity, mount bindings, execution bridge, stream and cancellation contracts | Feature-enabled builtin contracts, guest boot/exec/import/network/strategy suites, signed artifact path with verified payload and pinned fixtures; HVF and KVM separately. |
| Docker Sandboxes | Kit admission, agent-specific argv/seed, headless support, env-only secret transport, mount pins, runtime stop semantics | `boundary-sbx`, dedicated test identity/provider credentials and optional SBX artifact smoke. Unsupported mounts/modes remain refusals. |

### Interaction surfaces

| Surface | Shared path and existing evidence | Qualification limit |
|---|---|---|
| Local CLI, terminal and redirected/JSON output | Catalogue and raw-argument contracts; command journeys; ready CLI/JSON tests; PTY/piped selection | This run does not manually operate every installed provider's terminal UI. |
| TUI | Same dispatch and command traits; ready journey and project navigation/editor contracts; terminal bridge contracts | ACP renders summaries, but has no interactive follow-up or permission dialogs; requests without pre-approval are denied. A matrix ACP option success does not imply full TUI ACP interaction support. |
| HTTP API and web | API command frontend, session admission, command outcomes, terminal stream; project and daemon component suites | Browser/network sessions do not gain local-owner profile or host-path authority. |
| Local daemon and remote relay | Same catalogue with origin/authority checks; builtin-dispatch/daemon/differential parity suites | “builtin backend” parity means in-process dispatch, not a real builtin VM. |
| Squad | Unattended frontend, evaluation/repair, workflow and verdict suites | Interactive recovery is not inferred for unattended tasks. |
| Queue/worker | Admission, pinned images, lease execution and worker terminal exchange suites | External work-server/service availability needs its own boundary evidence. |

### Sustained regression strategy

1. Keep capability/adapter differences in the registry and shared resolver. Every
   real agent launch must use `resolve_agent_options`; preview `build_options`
   callers are test-only after this repair.
2. Keep one ordinary stdio lifecycle for launch, wait, cancellation and output
   drain. Specialized drivers must demonstrate those same lifecycle boundaries
   while retaining ACP, automation, DraftSync or workflow recovery semantics.
3. Run the agent/runtime/workspace/mode matrix at the shared boundary. Add a
   command journey when the caller makes a distinct policy, authority or I/O
   decision, not a redundant copy for every provider.
4. Exercise both successful launches and refusals before side effects, then
   failures during create, handshake, wait, final output, cancellation and
   recovery. Retain alias-versus-guest-link regressions as explicit cases.
5. Keep the registered local gate required, and qualify external implementations
   through the manifest boundary/guest/artifact suites. Missing capabilities are
   blocked evidence, never a skip counted as success.

### Validation record

Final manifest and lint results are recorded below when the runs complete.
Earlier diagnostic runs are not passing evidence: sandbox loopback restrictions
and long Unix socket paths blocked tests; one initial cancellation fixture failed
because fake `stop` does not terminate fake `run`. The corrected fixture models
that daemon behavior explicitly after observing the stop request.

No real provider task ran on the host. No live Docker, Apple, SBX or microVM
provider session has been claimed from these local fake-runtime tests. Native
qualification requires the manifest's explicit host-resource grants, payloads,
fixtures and (where applicable) isolated provider credentials.

## Systematic redesign (2026-12-04)

A second, read-only review of all launch families found that the failures are
structural rather than local. Each caller assembled its own launch from about
25 ordered steps:

- `chat`
- `exec prompt`
- workflow factory
- dynamic leader
- phase containers
- authoring helper
- audit
- squad launcher
- queued project job

Every new invariant (mount pins, private settings, profiles, PTY handoff,
worktree retention, cancellation) was added to whichever caller failed first.
The other callers then failed the next time. The fix is the single
`command::launch` pipeline and the host-tree trust classes now specified in
`design.md` ("Agent launch pipeline", "Host settings delivery"), plus
global-only process-scoped settings.

### Defect catalogue

Status: open unless marked. P0 means it blocks ordinary launches; P1 means
one scenario launches and another fails; P2 means degraded or misleading
behavior.

| # | P | Scenario | Defect | Root-cause class |
|---|---|---|---|---|
| E1 | P0 | macOS, any agent with existing HOME settings (Claude with `~/.claude.json`) | No-follow reads stage `linkat` pins in `HOME.parent()` (`/Users`, root 755), which fails with EACCES. Settings staging is now fail-closed, so the launch aborts. | host-tree trust class |
| E2 | P0 | Named profile created from host settings on macOS | `ProfileStateSpec::seed` uses the same `parent()` staging, so it fails with EACCES. | host-tree trust class |
| E3 | P1 | `~/.claude.json` rewritten by a host agent; concurrent launches | "changed while reading" and `nlink != 1` checks fire intermittently. | host-tree trust class |
| E4 | P1 | Dotfile-managed or symlinked settings and skills, plugin trees over the budget, malformed or large `.claude.json` / `settings.json` | One entry aborts the launch, where it previously degraded. | host-seed leniency |
| E5 | P1 | Symlinked HOME, data home, AWMAN_HOME or XDG under an alias | Skill dirs, the project store and config anchors are read from a non-canonical spelling. | trusted base canonicalization |
| R1 | P1 | TUI or daemon started while builtin was unavailable | `DeferredBackend` misses `resource_label`, `remove_agent_checked` and `start_project_background`; project phases and profile reconcile fail. | wrapper forwarding |
| R2 | P1 | API worker | `CommandOwnedRuntime` misses `remove_agent_checked` and `import_image_in`; profiles get stuck in `closing`. | wrapper forwarding |
| R3 | P1 | Repo config sets `agents.auth.refresh.*` or `runtime.builtin.stateDir` | The CLI launches, but every TUI, daemon and web command is refused with `ProcessScopedSetting`. | process scope |
| C1 | P1 | `chat`/`exec --branch/--worktree` (Default) followed by any refusal | The worktree is created before policy, overlay, adapter or runtime refusals, and is retained, leaking a branch on each attempt. | admission before side effects |
| C2 | P1 | Subdirectory cwd, "current dir only" | `chat` discards the `MountScope` answer and `exec prompt` never asks. The whole repo is mounted either way. | admission |
| C3 | P2 | Headless resume whose launch fails | The real error is replaced by `NativeSessionNotFound`; cleanup errors also overwrite it. | tail ordering |
| C4 | P1 | Interactive `exec --automation`, then `chat --agent-session` | Turn-state formulas differ, so the resume is refused. | tail |
| C5 | P1 | Automation branches (chat interactive, exec headless/interactive) | `finish_agent_session` is skipped on errors; the PTY gate stays on and the TUI never sees the exit. | run guard |
| C6 | — | Headless `chat` (non-TTY stdin) | Not a defect: headless chat is a piped conversation (API clients supply stdin). The proposed refusal was reverted after the API chat journeys disproved it. | — |
| C7 | P1 | ACP on TUI/daemon/web | Agent stderr goes through `eprintln!`: it corrupts the TUI and is lost in the daemon. | run diagnostics |
| A1 | P1 | `new`/`edit` helpers on a fresh repo, owned setup or stale image | No image readiness step; fails at container start. | prepare stage |
| A2 | P1 | Default authoring, init, project setup with a custom agent | Trust review skipped, giving a hard refusal. | admission |
| A3 | P1 | Audit under API | Builds on `AgentEngine`'s base runtime instead of the command-owned one: no cancel, cleanup or terminal registration. | runtime ownership |
| A4 | P2 | Remote spec edit | Its own wait loop: no stop/remove on cancel, no pre-launch cancel. | run stage |
| A5 | P2 | Helper launch failures | The launch-error message was dropped; facts were reported before build. | start stage |
| W1 | P1 | Config `agents.launchMode: acp` | Every `exec workflow` is refused; with `--dynamic`, only after the leader ran. | transport preference |
| W2 | P1 | `--dynamic` or squad with Cursor/OpenCode 2 | Refused mid-run after worktree and images. The documented policy (explicit `--yolo` only) is kept; a strict dynamic leader is now refused in preflight. Squad remains unsupported for strict agents, as documented. | refusal before side effects |
| W3 | P1 | Step launch failure with a settings profile | `ProfileSession` dropped without `leave`; the retry finds a dirty profile; `enter_sync` skips reconcile. | prepare guards |
| W4 | P1 | Parallel steps sharing agent and profile | The second step fails `SettingsProfileBusy`, stopping the group. | admission |
| W5 | P2 | Leader crashes on startup | Exit code ignored; repair attempts burned with a misleading message. | run outcome |
| W6 | P1 | Docker Sandboxes with project, teardown or non-project worktree workflows | Refused only after steps or worktrees ran. | admission |
| W7 | P1 | Non-project worktree workflow agent steps and leader | No linked-worktree `.git` mount (chat and phases have one). | prepare stage |
| W8 | P2 | Dynamic leader | No profile, no auth recovery; config overlays, SSH dirs and skills dropped; policy misreported. | duplicated assembly |
| S1 | P1 | Queued project prompt job with several agents | Runs the alphabetically first agent; modes forced off. | intent carried in admission |
| S2 | P2 | Squad credential resolution | Now fatal: needs a clear message. | prepare stage |

Unrelated to launching, noted during the review:

- Squad `seed_task_dir` writes through links.
- `spawn_detached(current_exe())` has no test-binary guard.
- The project editor's PageDown/End underflow on an empty list.

These are tracked for follow-up and do not block this work item.

### Phased implementation

Every phase leaves the tree compiling with the registered local gate green.

- **A. Host-tree trust classes (E1–E5).**
  - Trusted-base anchoring and direct no-follow regular-file opens for
    host-owned roots.
  - Awman-owned pin staging for guest-writable roots.
  - Lenient host seeds with launch notices, bounded change retries, and
    restored Claude minimal-config fallbacks.
- **B. Runtime and process boundaries (R1–R3, C7, A3).**
  - Required wrapper operations.
  - Global-only process keys.
  - ACP diagnostics to the frontend sink.
  - Audits built on the command runtime.
- **C. `command::launch` pipeline; migrate `chat` and `exec prompt` (C1–C6).**
- **D. Migrate authoring, audit and remote spec edit (A1, A2, A4, A5).**
- **E. Migrate the workflow factory and dynamic leader (W1–W8).**
  - Admission of every step in preflight.
  - Transport preference and mode authority.
  - Profile guards.
- **F. Migrate the squad leader and queued jobs (S1, S2, W2).**
- **G. Matrix journeys per caller family through the pipeline; user docs.**

### Implementation status (2026-12-05)

Done (compiling; library suite green; affected component groups green in
isolation, with the same `cargo test` thread-pool flakes the pre-change
baseline shows):

| Item | Change |
|---|---|
| E1–E3 | `TreeTrust` in the seed copier: host-owned trees use direct `O_NOFOLLOW\|O_NONBLOCK` opens (no pins, nothing created in HOME or its parent) with bounded rereads. The Claude config reader and profile seeding use the same path. Actionable refusal text. |
| E5 | `path_guard::TrustedBase` is produced where HOME, the data home and the temporary directory are resolved; readers below a base never canonicalize again. The ad hoc canonicalization in settings staging, seeding and profile copies was removed. |
| Claude config size | The launch sanitizer drops host `projects` entries, matching profile seeding. |
| R1, R2 | Behavioral defaults removed from `ContainerBackend`; Deferred forwards everything. Apple gains `project_resources_present` and `project_runtime_endpoint` (crash recovery of project leases). `CommandOwnedRuntime` forwards everything. `AgentRuntimeEngine::remove_agent_checked` and `import_image_in` have no trait default, so the compiler enforces it for every runtime, wrapper and test double. |
| R3 | Process-scoped keys are global-only; dead repo/project state-dir comparison code removed. |
| C1–C5, C7 | `command::launch` pipeline (admit → prepare → start → run → tail). Chat and exec prompt are thin callers; `preflight_project_session` removed. One `SessionLaunchFrontend` per surface. ACP diagnostics go through `AcpFrontend::report_diagnostic`/`take_diagnostics`. Mount scope is honoured through `Session::scoped_to_directory`/`MountAuthority::narrowed_to`. Chat now receives granted fixed Git identities like exec prompt. |
| Headless I/O regression | `begin_agent_session()` always takes the frontend's session I/O; the frontend decides headless versus PTY. |
| A1–A5 | Authoring runs trust review for every session and makes the image ready; facts are reported after build; launch failures are reported once. Audits build on the invocation runtime. Remote spec edit gains image readiness, pre-launch cancel and stop/remove on cancel. |
| W1 | Config ACP still refuses a workflow with an ACP-capable step (owner decision). A dynamic run now refuses before the leader runs, checking the offered agents and leader. |
| W2 | Documented policy kept; a strict dynamic leader is refused in preflight. |
| W3 | `ProfileGuard` leaves a failed step's profile; workflows reconcile profiles before steps. |
| W5 | A leader that exits nonzero without a workflow is a leader failure. |
| W6 | `validate_workflow_runtime` runs before discovery and worktrees. |
| W7 | Default worktree steps mount the common Git directory, restricted by access. |
| W8 | `launch::build_agent` is the one build step for prompted sessions, workflow steps and the dynamic leader. Steps and the leader now report launch facts after the build, step policy reports carry the real yolo/auto, and the leader gets the worktree Git directory read-only. Helper (`new`/`edit`) launches show launch notices. Step run-option assembly stays in the workflow factory: its mounts (step views, squad workspace, per-step overlays) genuinely differ. The factory boundary is async (`execution_for_step`, `recover_auth_failure`, `stop_agent`), so a step launch, an authentication recovery's bounded host refresh and a runtime stop never block the executor. |
| W4 | `Workflow::validate_concurrent_profiles` refuses steps with no dependency path between them that share an agent and settings profile (unless `maxConcurrentSteps` is 1). Static workflows are refused before prerequisites and worktrees; a dynamic or squad leader receives the error, naming both steps and the `depends_on` fix, through the repair loop. The leader's workflow guide states the rule. |
| S1 | Queued project jobs run their admitted primary agent. |
| S1 (modes) | Queued project jobs take the dispatching frontend's flag defaults (`frontend_bool_default`), as the same request through ordinary dispatch would. |
| Image HOME | Docker and Apple use one rule with builtin's intent (`effective_image_home`): declared absolute `HOME`, else `/root` for a root user, else `ImageHomeUnknown`. The Dockerfile `USER` guess (`detect_container_home`) is removed; agent launches and workflow phase containers propagate the refusal (owner decision). |
| Mode gaps | A non-strict agent without flags for a mode: explicit request refused at admission (policy) and in the engine (explicit `--yolo` on any path), including dynamic leaders and workflow steps in preflight; a defaulted one launches without it and `launch_notices` warns on every path (owner decision). Copilot `--auto` and OpenCode 1 `--yolo` carry specific refusal text. |
| W8 (leader inputs) | The dynamic leader receives configured directory overlays and skills; SSH directories stay excluded because it only writes `workflow.toml`. |
| S2 | Squad credential failures name the reason. |

### Review pass (2026-12-05)

Three independent reviews of the whole branch (launch pipeline and commands;
engine and data layers; workflows, squad, projects and docs) found 37
problems. Resolved:

| Area | Resolution |
|---|---|
| Workflow admission | `command::commands::workflow_admission` admits every step and `on_failure` agent through the policy step before any side effect (static, resumed, and inside the leader/squad repair loops); a dynamic run admits its leader and offered agents where a fresh run is committed. Replaces four partial checks and the always-stdio launch-mode map. |
| Effective modes | The policy step owns strict-mode admission and decides effective yolo/auto: a defaulted mode an agent cannot deliver is not in effect (no flag, no ACP auto-approval). `exec workflow` tracks `--auto` explicitness. |
| Agent precedence | `Workflow::step_agent`/`remediation_agent`; `on_failure` defaults to the configured agent as documented, not `claude`. |
| Shared steps | `launch::credentials` (refresh near expiry, then resolve) for every launch; helpers build through `build_agent`; `session::stop_cancelled_agent` for every cancellation, failures shown to the user; one launching message. |
| Turn state | Workflow steps leave profiles by `launch::turn_state`; the workflow engine reports step success. |
| Structure | Project launch helpers moved to `command::project::agent_launch`; route context in `run.rs`; typed refusals replace two panics; redundant queued-job recheck and image preparation removed; kept worktree reported once. |
| Engine and data | Trusted bases (`TrustedBase`) produced once at the source; trust-classed readers (no pins in host-owned trees, precise refusals); one image-HOME rule per backend; shared host-CLI backend operations; injected image builder instead of test seams; side-effect-free project admission query; anchored repository mask walk; dead skill code removed. |
| Tests | Runner-dependent failures were invocation errors (plain `cargo test` instead of the registered gate). The socket-dir test compares canonical roots; the project terminal matrix is one test per frontend kind; two test warnings fixed; recorded proptest seeds from shared-process runs were not kept. |

Launch sweep (every launch on the common steps):

| Launch | Now |
|---|---|
| Squad leader | Policy step (implied yolo) and the shared credentials and build steps in the evaluator; the squad engine only seeds the task directory and drives the built leader. |
| Readiness/setup audits | `AuditLauncher` injected into the init/ready engines; `CommandAuditLauncher` runs the policy, credentials and build steps. The engine's private `AuthEngine` and hard-coded `--auto` are gone. |
| Authoring helpers | The policy step runs in `prepare_authoring`; `edit` tracks `--auto` explicitness. A refused mode no longer allocates a draft first. |
| Dynamic leader | Uses its policy outcome for its modes and reports it. |
| Build step | `build_agent` resolves the paradigm options itself (queued jobs re-check through `build_agent_checked`); it is the only caller of `AgentRuntimeEngine::build`. `LaunchReports` carries `report_launch`, so launchers without an agent terminal report the same way. |

Kept deliberately:

- `AgentRuntimeEngine` keeps defaults for optional runtime capabilities, with
  the forwarding test for `CommandOwnedRuntime`, its one production wrapper.
  Removing the defaults would add ~2,000 lines of explicit bodies to test
  doubles without changing production behavior.

Gate evidence: `AWMAN_TEST_TMPROOT=/tmp/awt cargo xtask test run --gate local`
on macOS arm64 (2026-12-05): all selected suites passed. The local gate needs
`AWMAN_TEST_TMPROOT` at a path short enough for Unix sockets; under the
default macOS temp root every suite is `BLOCKED[tempdir]`.

### Workflow admission audit (2026-12-06)

| Area | Resolution |
|---|---|
| One admission | `WorkflowAdmission::check` (static, resumed, generated) and `check_dynamic` (leader and offered agents) own every workflow refusal: a named project on a remote session, owner-local settings profiles, `repo`/`repos` selectors, context scopes and overlays, the named project's launch plan for every agent, and each agent's `settings_profile::admit`. Each runs before images, credentials, worktrees, leases or containers; a generated workflow meets all of them inside the repair loop. Only a missing project Dockerfile is checked after it. |
| One agent list | `Workflow::launched_agents` names every step and `on_failure` agent (with the available-agents hint) for admission, the prerequisite plan and the Dockerfile check. The plan is built once and feeds the trust review. `on_failure` agents are admitted with the access the factory launches them with. |
| Shared preparation | Static and dynamic runs plan worktrees, then lease, then prepare through one `prepare_run_worktrees` and `ProjectRun::open`. `execute_prepared` is a method of the command; access is computed once (`ExecWorkflowCommand::access`). One `workflow_agent_image_tag` for steps and the leader. |
| Async factory | `recover_auth_failure` awaits the bounded refresh; `stop_agent` runs its blocking runtime calls off the executor. A failed leader wait is a leader failure, never exit code -1. |
| Errors | `From<CommandError> for EngineError` replaces `engine_refusal`; `CommandError::WithContext` removed (labels keep the variant through `name_refusal`). Typed `WorkflowPhasesUnsupported`, `DataError::ConcurrentSettingsProfile` and `WorkflowStepWithoutAgent`. Core messages name `awman …` fixes only. |

### Workflow admission audit, second pass (2026-12-06)

| Area | Resolution |
|---|---|
| Lease workflows | The lease policy (no setup/teardown, granted overlays only) moved from `execute_prepared` into `WorkflowAdmission::check`'s runtime check as `LeaseWorkflowRefused`, so it runs before any lease, worktree, image or credential and reaches a dynamic leader's repair loop. |
| Squad evaluation | The leader and its pool are admitted by `check_dynamic` (replacing the ad-hoc leader policy), with the task's context scopes and a project job's agent, before leases, image preparation, refresh or builds. A triggered named-project task is refused once (`SquadProjectWorkflowUnsupported`, naming `awman squad remove`/`add`) before validation or step images; the two later `ProjectRemoteMissing` refusals are gone. A project job's admitted image comes from `AdmittedProjectJob::image_tag`, once. A daemon credential failure keeps its type; the daemon context goes to tracing. |
| One stop | `AgentExecutionFactory::stop_agent` takes the execution's `CancelHandle`, has no default and delegates to `session::stop_cancelled_agent`; the engine reports a failed stop through its frontend, and the squad countdown stops an expired leader the same way. |
| One agent list | `Workflow::launched_agents` returns `LaunchedAgent { label, agent, source }`; admission no longer zips it with a second walk, and the plan, narrowing and Dockerfile check take the same list. `Workflow::uses_settings_profiles` is the one profile test. |
| One definition | Transport is part of `check_agents`: each agent's definition is resolved once by `AgentEngine::resolve_definition` and fed to `resolve_agent_policy_for` and `settings_profile::admit`. The ACP fallback refusal is `WorkflowAcpFallbackRefused`. |
| Read-only once | Each agent's access is checked by its policy step; `check_workflow_access` keeps only the command-level read-only plus setup/teardown rule. |
| Question order | A static run asks mount scope, existing-worktree and resume right after admission, before the lease and prerequisites, as a dynamic run does. A dynamic resume's Fresh answer no longer re-checks Dockerfiles; the fresh preflight does. |
| Typed repair loop | `validate_generated_workflow` and `WorkflowRepairLoop::record` carry `CommandError`, rendered only for the repair prompt; `Exhausted` is `WorkflowRepairExhausted` (delegating class, code and stage to the last refusal). Missing Dockerfiles are `AgentDockerfilesMissing`. |
| Worktrees | `prepare_with_existing`, `finalize` and `complete_merge_after_fix` are plain blocking functions run on the blocking pool; production and tests share `ProjectWorktreeSet::prepare`. The plan's primary is only borrowed for the questions; the leased set owns it. |
| Smaller | `--overlay` is parsed once by admission; `WorkflowAccess` (command access plus a named `--plan`) is handed to the step factory; `ProfileScope` replaces `settings_profile` plus `profile_owner`; `WorkflowAgent::named` takes `model_requested`; flag conflicts are `InvalidFlagValue` (exit 2); `repo`/`repos` refusals are `WorkflowRepoScope`. The phase path stays synchronous inside `block_in_place` (documented on `run_phase`). `probe_agent_cli_version` has no trait default. |

### Workflow and squad audit, fourth pass (2026-12-06)

| Area | Resolution |
|---|---|
| UI keys in core text | Step and leader narration (`program_status.rs`, `dynamic.rs`) and the engine's `AvailableActions` reasons (`control.rs`) no longer name Ctrl-W, Ctrl-S or Ctrl-C; they state what happened and the action ("use the workflow control board", "abort the workflow"). The TUI adds its own keys: the status bar already shows Ctrl-W while a workflow is active, and the control board appends "Switch with Ctrl-S." to the restart reason when `parallel_peers_running > 0` (`render/dialog/workflow.rs`). The CLI and web, which have no such keys, now show the neutral text. |
| One transport resolver | `check_agents` decides transport with `LaunchPolicy::resolve_launch_mode` (the resolver `chat` uses) instead of its own copy. An ACP-capable agent is the typed `WorkflowAcpUnsupported { label, agent }` (exit 1, preflight, `workflow_acp_unsupported`, HTTP 409) instead of `NotImplemented`; `AcpUnsupported` maps to `WorkflowAcpFallbackRefused`. The fallback warning is `LaunchPolicy::acp_fallback_warning` (naming `awman config set agents.acpFallback error`), shown once per distinct agent per invocation, not per step, repair attempt or `check_dynamic`. |
| One offered list | `workflow_preflight::offered_agents` (section, agents, warnings; parameterised by key label and missing-Dockerfile policy) serves the dynamic leader (`agents_section_for_leader`) and squad. Squad's pool is built from its list, so a pool spelled in another case, or no pool (every discovered agent), is admitted and prepared exactly as the leader is shown. `squad.agentsToModels` keeps the `Fail` policy; step agents outside the pool are still built after generation. |
| Typed errors | A leader from `defaultLeader` that is unavailable is `LeaderConfigured { origin, error }`, delegating exit code, stage, code and HTTP status to the refusal and naming `awman exec workflow --dynamic --leader <agent::model>`. `Workflow::load` and `Session::open_worktree_for` failures propagate as `DataError` (the static run's report still says "loading workflow"). |
| Overlays once | `WorkflowAdmission::collected_overlays` collects the command's overlays once; `check_dynamic` checks their context scopes, and squad uses that same set for the leader's prompt inventory and its launch (WI 0117), so its own collection and pre-check are gone. The dynamic leader launches with the same set. |
| Mount access once | A static run's command-level access comes from `workspace_access::admit_workspace_access`, and the read-only notice reports that effective access. |
| Smaller | The step factory applies modes with `AgentPolicyOutcome::apply_modes`; the dynamic leader's admitted `WorkflowAgent` is carried in `LeaderSelection` and `LeaderLaunch` instead of rebuilt; `WorkflowAdmission::check` takes the `launched` list its callers already built. |

### Single-agent launch audit, round 4 (2026-12-06)

| Finding | Resolution |
|---|---|
| A (security) | The shared credentials step had started refreshing near-expiry credentials on the host for every launch, widening `HostAgentPinger` trigger (c). It is split by type: `launch::credentials::resolve` (chat, `exec prompt`, authoring, audits, squad and dynamic leaders) cannot reach the monitor, and `launch::credentials::workflow_step_guard` (only the workflow step factory, as on `main`) keeps the 30-second bound, advisory warning, `ping_excluded_roots` and off-executor resolution. This supersedes the review pass's "refresh near expiry for every launch". `security.md` (c) names the function and its one caller. A Linux component test proves an expired-credential `exec prompt` never pings or enrolls a refresh authority, next to the existing test that a workflow step still does. |
| B | The redundant-flag warning names `agents.flags.<agent>` and the full `awman config get agents.flags.<agent>` command (a `-` value cannot be written by `config set`), once per agent and flag. `--agent-flag` help, the command reference and doc comments use the current key. |
| C | `new spec` no longer wraps every failure in a second "failed to create spec" report: each failure is reported once, by the shared authoring step that failed (as in `edit` and the other `new` commands), and the returned error is the result. Moving to a single top-level report would have required un-reporting the shared authoring helpers for every authoring command. |
| D | `new spec`, `new workflow`, `new skill` and `new agent` admit the launch (`prepare_authoring`/`prepare_new`) before any title, kind or summary question; `require_authoring_runtime` stays first, the destination checks (`require_destination`, a local spec's directory) run once the path is known, and no seed or draft exists before admission. Leases are held until the launch. |
| E | `launch::audit::cancel_on_ctrl_c` is removed: Layer 2 never reads process signals. The CLI frontend gives every local run a cancellation token (`Dispatch::with_cancellation`) and cancels it on Ctrl-C, then waits for the command, so `init`, `ready` and `project setup` still stop and remove their audit agent. A relayed run keeps forwarding Ctrl-C to the daemon. Behaviour change: a local command that does not observe cancellation no longer dies on Ctrl-C, matching relayed runs. |
| F | `edit workflow|skill|agent` staging (the `git` origin lookup, the writable repo context and the bundle copy) runs off the executor. |
| G | `HasAgentFrontend::container_frontend_for_pty` and `AgentLaunchFrontend::automation_host` have no default; every production frontend (CLI, CLI parallel, TUI instance, API, squad unattended) and test double states its answer. Behaviour unchanged. |
| H | `launch_policy` no longer re-exports the trust items (`ready` imports them from `agent_trust`). Authoring and audits resolve credentials with the engine that enforces the decided access, the same engine that builds, as `chat` does. |
| I | `require_repository_mount` returns the typed `EditError::RepositoryMountRequired { command, git_root }`, so `new spec` names itself instead of "editing a spec". |
| J | The `launch` module docs list stages 1–5 before the off-executor note. `commands/agent_setup.rs` keeps its name: renaming it would touch every lane's imports while they change in parallel. |

### Errors and dialogs audit, round 4 (2026-12-06)

| Area | Resolution |
|---|---|
| Workflow dialog answers | The CLI relay answered the control board and the step-complete question with keys Layer 2 never decoded, so a relayed `exec workflow` paused instead of advancing. Both are now answered with `DialogResponse::Workflow(WorkflowChoice)`. Layer 2 owns the table: `WorkflowControlBoardState::choices` / `WorkflowStepConfirmState::choices` (offered choices and labels) and `WorkflowChoice::key` (`>`, `v`, `^`, `<`, `f`, `r`, `p`, `a`, `W`); `DialogRequest::accepts` refuses a choice the board did not offer. The CLI prints those keys and labels, the TUI keeps its arrows, Enter, Ctrl-C and the Ctrl-W hop (character keys go through the same table; any other character no longer pauses the workflow), and the web keeps its buttons. `every_keyed_board_choice_decodes_to_its_action` proves each CLI key decodes to its action. Mount scope and agent auth keep their character answers, which every frontend already sends as Layer 2 decodes them. |
| Dead dialog kinds | `YesNoCancel`, `WorkflowYoloCountdown`, `Loading` and `KeySetupNotice` had no producer and were removed from the wire, with `awaits_answer` (every dialog is answered now). The TUI keeps its own `Loading` and countdown dialogs (the countdown state moved into the TUI), and its notice lost the dead copy keys. The web countdown is the local `CountdownView`; the action matrix lost the four rows. |
| Refusal classes | `AgentModeUnsupported` is exit 2, stage `preflight`, code `agent_mode_unsupported`, HTTP 400 (a plan-mode refusal keeps `native_capability_unavailable` / 409). `DataError::refusal_code` gives `workflow_step_without_agent` and `concurrent_settings_profile` exit 2 / `preflight` / 400 whether they arrive as `Data` or `Engine(Data)`. `EngineError::exit_code` is exhaustive. |
| One HTTP status rule | `ApiError::from_command_error` uses `CommandError::http_status` alone (as queued `error_status` does), so an engine refusal no longer reads 500 at admission and 400 in a result. `ApiError::ALL` lists only codes routes raise themselves; `agent_failure::SYNCHRONOUS_STATUS` (no caller) is gone. |
| Error text | Fixes moved into the errors' own text as `awman …` commands (merge fixes, remote target setup via `remote.targets`, which replaced the stale `--remote-addr`/`defaultAddr` hint, the prerequisite report and its grant options, unknown command/flag suggestions), so the TUI, the API and relayed CLI runs see them. `format_error` is `awman: {err}` plus `cli_hint(code)`, which the relay applies to `ErrorWire.code`. |
| Typed project codes | `data::project::ProjectErrorCode` (snake_case wire spelling unchanged, `as_str`, `http_status`) is the code of `ProjectOpError`, `ProjectIssue`, `ProjectEditorIssue`, `ProjectIssueWire`, `BindingDiffIssue`, `MalformedProjectView`, the unavailable project entry, `ProjectUnavailable` and `ProjectOpErrorData`. `PROJECT_CODES`, its source-scanning test, `project_status` and the string fallbacks are gone; `CommandError::project_code` lets `http_status` delegate once and `From<CommandError> for ProjectOpError` keep the code (`project_operation_unavailable` for a failure that is not about the project). One code has one status: typed project refusals that read 400 now read 422 like their operation twins, and `not_found` is 404. `ProjectResult::Error.code` stays a string because it can carry any command code. |
| One exit rule | A foreground automation run stored 130 for any cancelled run, over a provider's nonzero exit. It now stores `session_exit_code_of` (the session rule over the exit code) and only lifts a failed automation's 0 to 1. `SessionLaunchOutcome` has `agent: String` and `exit_code: i32`; a missing exit is the `RuntimeWaitFailed` error, never an absent code. |
| Typed dialog errors | Init, ready and workflow dialogs pass a cancelled dialog through as `Aborted` (130) instead of an internal `Other`; the outputs directory failure is `DataError::Io`. `CommandError::command_secrets_lost` (no caller) is removed. |

### Engine and image preparation audit, round 4 (2026-12-06)

| Finding | Resolution |
|---|---|
| F2 Four launch image-readiness mechanisms | `AgentEngine::ensure_agent_image` (with `ImageReadiness::{Launch, WorkflowStep}`) is the one Layer 1 entry, keyed on `image_setup_root(session)`. Building runtimes run `prepare_session_images` (a launch: `Build` for a project-owned root, `BuildTrustingInstalled` for a repository; a step: `BuildMissingOnly`, since its caller refreshed the pool once); importing runtimes run the root family's preparer (`with_setup_root`) through `AgentImagePreparer::prepare_for_run` (launch `CheckOnly`, step `ImportOnly`, one no-cache rebuild for lost Apple content). Then the CLI major check on the blocking pool. `ensure_available` (sync build, unlabelled image, no lease or cancel), `ensure_owned_images` and the workflow/squad hand-rolled sync build are gone; `launch::prepare::ensure_image` and `workflow_preflight::ensure_agent_image[_with_build_output]` are thin callers (squad's `BuildOutputTarget` rides `ImagePreparationSink::build_started/build_output/build_finished`). Definition resolution, lookups and builds run on the blocking pool. Kept: lease-image path and refusal, the definition-changed warning naming `awman ready --agent X --build`, `AgentRequiresProjectImage` for a repository, `ProjectAgentImageUnavailable` naming the project (mapped in Layer 2 by `agent_launch::image_error`), kit runtimes skipped. Stage failures are typed (`ImageStageFailed`, `ImageSourceMissing`, `ImageBuildFailed`, `ImageUnverifiable`, `AgentDockerfileMissing`), custom definitions wrapped by `custom_build_error`. |
| F3 [SECURITY] setup pass hashed one read, built another | `build_setup_images` builds every image as a staged `ImageBuildSpec` through `build_if_needed`: `SessionImageInputs::stage_project`/`read_agent_recipe`/`stage_agent` read each recipe once (project-owned without following links), hash those bytes and build a private copy (`StagedBuild`), the agent's pinned to the base under the base's lease. `build_runtime_coordinated` is deleted. Force = `forces_build()` or a rewritten custom recipe; an installed image is otherwise kept, except that `SessionSetup` rebuilds a Stale/Unlabelled one in the pass (warn-and-keep). `ready`'s separate `SessionSetup` pre-pass is removed (the pass already syncs each agent Dockerfile). `prepare_session_images` stages the repository base too and does its lookups and reads on the blocking pool. |
| F4 `ready --refresh` discarded the typed image error | `ReadyEngine::image_error` keeps `status.selected(agent)`'s `Arc<EngineError>` (and a CLI-major mismatch); the audit reports `AuditRunFailure::Launch(error)` as `init` does. `AuditRunFailure::launch` is deleted. |
| F5 Importing passes flattened errors | Import stage failures carry a typed `EngineError` derived from the stage (`image_prep::stage_error`): `ImageStageFailed { agent, tag, stage, reason }`, and `ImageSourceMissing` whose Display is the configuration-naming guidance; the base's stage is `ImageStageFailed { agent: None, .. }`. Rows still show the stage's own reason (`setup_images::status_text`). `prepare()` returns `availability()`'s typed error unchanged, asked on the blocking pool. |
| Nit: ping exclusion roots twice | `ready::host_agent::ping_excluded_roots` is the one helper; `ready` and `launch::credentials` (a re-export) use it. |
| Nit: `--prepare-only --refresh` in Layer 1 | The engine check is gone; `ReadyCommandFlags::check_conflicts` refuses it as `InvalidFlagValue` (exit 2) for parsed and hand-built commands. An engine given both still never pings or audits. |
| Nit: blocking customised-Dockerfile read | `tokio::fs` read of the configured project Dockerfile, named in the warning. |
| Nit: Debug in user text | `project setup`'s audit outcome uses `StepStatus::label`. |
| Nit: `installed()` vs `image_decision` | One rule: fail closed. `installed()` returns `ImageUnverifiable` on a failed lookup; ready's other-agent check reports it as that agent's failure. Treating it as absent would start (or advise) a build the runtime never confirmed; present would reuse an unchecked image. A runtime that declares it has no image metadata (a typed `NotImplemented`/`UnsupportedOnRuntime`) is not a failed lookup: it is checked by existence, and `build_if_needed` builds without label verification there. |

Behaviour changes: a launch builds its missing agent image labelled and under the build lease (previously unlabelled, then rebuilt by the next launch); a workflow or squad step checks the CLI major and, on a repository, refuses a missing project image with `AgentRequiresProjectImage`; Apple content recovery applies to launches too; failures carry typed variants (some texts gain the agent and tag).

### Interrupts and authoring order, round 5 (2026-12-06)

| Finding | Resolution |
|---|---|
| 1 Ctrl-C ignored at a local CLI prompt | Round 4 selected on SIGINT in the task that ran the command, so a prompt blocked in `read_line` could not be interrupted and the Enter that followed took the default (mount the Git root). `frontend::cli::interrupt::CliInterrupt` now owns the CLI's two-stage Ctrl-C on a listener task of its own (a persistent SIGINT stream, so no press is lost between waits). Every CLI invocation installs `InputInterruptGuard` with the invocation token, so on a terminal a prompt reads keys through the raw-mode editor (`helpers::edit_line`, previously relay-only): Ctrl-C cancels the token, the prompt returns `Interrupted` and the mount-scope question answers `Abort` (`CommandError::Aborted`, 130); a token cancelled elsewhere ends a waiting prompt too. A raw-mode Ctrl-C counts as the first stage. Piped stdin is still read line by line. `clean`'s confirmation goes through the same reader. The slot is process-wide (the terminal is), so a relayed dialog's guard nests in it. |
| 2 Second Ctrl-C exited past the daemon's forced stop | `frontend::daemon` reads only SIGTERM (Ctrl-Break on Windows) itself. The CLI hands a foreground daemon `DaemonStop { drain, force }`: the first Ctrl-C drains (`StopMode::Drain`), the second cancels `force`, which the daemon claimed (`CliInterrupt::claim_force`), so it runs `StopMode::Now` (jobs cancelled, leases released, listeners and sidecar removed) and returns instead of the CLI exiting 130 past it. A third Ctrl-C exits at once. A command that claims no force stage exits 130 on the second Ctrl-C, as before. |
| 3 Layer 2 read signals in four places | The CLI relay loop forwards the invocation token's cancellation as one `Cancel` (and interrupts open dialogs); a Ctrl-C typed at a relayed prompt cancels the same token. The unused `repeat` timing is gone (the field stays on the wire, always `false`). `RemoteCommand` takes the invocation token (`with_interrupt`, replacing `FollowInterrupt`): `--follow` detaches on it without cancelling the server job, and the session-setup wait reports "Polling interrupted… still running server-side" without waiting out a 5 s poll sleep. `daemon logs --follow` stops on `DaemonCommand`'s token. No `tokio::signal` remains under `src/command`, `src/engine` or `src/data`. Frontend-owned listeners (`attach` detach, `agents --watch`) are unchanged. |
| 4 `new workflow|skill|agent` asked mount scope late | `prepare_authoring` asks `require_repository_mount` after its agent-independent refusals (`AuthoringWorkspaceReadOnly`, `admit_workspace_access`) and before the agent, trust review, any question, seed, stage or draft. The separate calls in `edit::artifact::run`, `edit spec` and `new spec` are gone, so every authoring path asks once, in the same place, with the named-project skip and the typed `RepositoryMountRequired` unchanged. `new spec` now asks after its template and seed lookups (which only refuse). |
| 5 Stringly `new spec` errors | A nonzero agent exit is `EditError::AgentExited { command, exit_code, kept }` (the local work item path, `None` for a remote draft) and a blank result `EditError::BlankWorkItem { command, path }`; the work-item read failure stays a typed `WorkItemError`. Texts unchanged. |
| 6 Trust prefix and executor | `ensure_agent_trusted` is `check_agent_trust` (definition and trust-store reads, no question) plus `TrustCheck::ask` (the question and the approval record). `launch::admit` and `prepare_authoring` run the check and `resolve_definition` off the executor and ask on it; `prepare_authoring` reports a trust refusal with its `"{label}: "` prefix like its other refusals. |

Behaviour changes: Ctrl-C at a local CLI prompt aborts the command (130) instead of being ignored until Enter; local CLI prompts on a terminal use the raw-mode line editor (Esc gives up, Ctrl-D is end of input, no cursor movement); a foreground daemon's second Ctrl-C forces the stop it then finishes, and a third exits; a Ctrl-C during an `exit`-initiated drain counts as the first stage; `remote session start` notices an interrupt within one poll instead of after the 5 s sleep.

### Workflow and squad image readiness audit, round 5 (2026-12-06)

| Finding | Resolution |
|---|---|
| 1 Second image-readiness path in prerequisites | `WorkflowPreflightPlan::prepare_images` lost its own base pre-check: after the pool's one stale refresh it calls `ensure_agent_image` for every image check (an installed image is kept, a missing one built, a repository's missing base refused with `AgentRequiresProjectImage`, a project-owned folder's built), as `chat` does. Presence is `AgentEngine::image_installed` (now `pub(crate)`, blocking pool, fail-closed `ImageUnverifiable`); the runtime probe is `availability()` on the blocking pool (typed, no `Other`); `record_image_readiness` runs `workflow_image_preparation` on the blocking pool. Kept: the headless agent-setup gate, the import provenance re-check, kit skipping, `WorkflowPrerequisitesUnresolved` with source guidance. |
| 2 Squad pool derived three ways | `LocalTaskEvaluator::run_pool` computes the run's pool once (leader, then `offered_agents`, case-folded). A directory task checks configured agents (and, with no pool, its leader candidates) by definition, not by Dockerfile, so a first run with a pool is no longer refused for recipes its preparation has not written yet. `prepare_run_images`/`prepare_task_images` take that pool; `directory_workspace_agents` and the discovery inside `prepare_task_images` are gone, so an unoffered recipe is not built. Kept: task-owned recipes (WI 0105), legacy migration, `require` before the leader, run events. `PreparedImages::require` is the typed `SquadAgentImageNotPrepared` naming `awman squad trigger <task>`. |
| 3 Double refresh and admission | `ExecWorkflowCommand::with_caller_admission(CallerAdmission { workflow, agents, images_prepared })`: the squad evaluator hands over the workflow it admitted inside its repair loop (`validate_generated_workflow` now returns the admitted agents) and whether it prepared the step images. Used only while the file still holds that workflow; then the command neither re-admits (no second ACP fallback warning) nor refreshes/ensures again (`start_prerequisites`/`prepare_images` only report readiness). The evaluator prepares the workflow command's own image scope (`WorkflowPreflightPlan::for_workflow(..).image_agents()`), reported against the run. A directory task's pinned images keep the command's CLI check. |
| 4 `LeaderConfigured` coverage | `resolve_leader_model` returns `LeaderChoice { agent, model, origin: LeaderOrigin }`; `LeaderSelection` and the dynamic plan carry the origin. `check_dynamic(leader, offered, origin, sink)` admits the leader attributed (definition, transport, modes, profile, project preflight) and the offered agents unattributed; the run's own refusals are never attributed. The leader's image failure in prerequisites is attributed too. The `exit_code() == 1` gate is gone; `attribute_leader_error` is replaced by `LeaderOrigin::attribute`. |
| 5 Strings | Outputs-directory failures (`dynamic.rs`, `exec_workflow/prepare.rs`) are `DataError::Io`; the step factory's overlay collection uses `?`; pool key collisions are `AgentPoolKeysCollide`, a repository pool without Dockerfiles `AgentPoolDockerfilesMissing` (init and `awman config set …agentsToModels.<agent> ""` fixes); an invalid `defaultLeader` is `DefaultLeaderInvalid` naming `awman config set workflows.dynamic.defaultLeader`. All exit 1, stage `preflight`. |
| 6 Blocking definition resolution | The step factory resolves the step agent's definition once on the blocking pool (`resolve_definition_off_executor`, now `pub(crate)`) and feeds both `workflow_agent_policy` (now taking the definition, via `resolve_agent_policy_for`) and `enter_sync`. `refresh_stale_workflow_images` and `prepare_task_images` resolve off the executor; `prepare_task_images` inspects its images on the blocking pool. |
| 7 Two setup-root rules | `workflow_setup_root` is deleted. `image_prep::image_setup_root` is the one rule (recipes are read from the root the image is built from): the Dockerfile checks (`launched`, `validate_dynamic_agent_dockerfiles`, the dynamic preflight) and `refresh_stale_workflow_images`, which now provisions, hashes and builds from `SessionImageInputs::for_session`. |

Behaviour changes: a named project with project-owned setup and no base image runs `exec workflow` and `--dynamic` as `chat` runs (the base is built); a repository missing its base reports the refusal in the prerequisite report (`WorkflowPrerequisitesUnresolved`, explanation naming `awman ready --build`) instead of returning it bare; workflow prerequisites check every installed image's CLI major as a launch does; a squad directory task with a pool runs on its first run and builds only pool agents; a squad run's failed stale rebuild and ACP fallback warning appear once; a worktree session's workflow Dockerfile checks read the worktree, as its image builds do.

### Engine and image preparation audit, round 5 (2026-12-06)

| Finding | Resolution |
|---|---|
| 1 [SECURITY] builtin local-builder source pass hashed one read and built another | `prepare_local_image` builds base and agent the way the runtime pass does: under both source-store leases `SessionImageInputs::stage_project` reads, hashes and stages the base (a project-owned root's without following links, its `.dockerignore` pinned beside the copy), and after provisioning `read_agent_recipe` → `agent_inputs` (on the base id installed now) → `stage_agent` stages the agent pinned to the base tag. The staged request is retargeted to the source store and platform and built by `build_source(staged, repo, …)`, which labels it from the staged inputs (`with_inputs`) and owns the copy until the builder exits. `last_build_inputs` is `StagedBuild.inputs`; no read happens on the executor. A missing base recipe is `ProjectDockerfileMissing`, a missing base `AgentRequiresProjectImage`. `label_build`/`label_runtime_build`, `BuildRequest::read_recipe` and the duplicate labelling in `HostLocalImageBuilder::build` are deleted; the host builder refuses a request without inputs/repo labels and runs `validate_setup_context`. `build_source_if_needed` is not used by `ready` because the caller already holds both non-reentrant leases (base before agent, through the import); it had no other caller and was deleted in round 6. Kept: `BaseImageChanged`, receipts, leases, `BuilderUnreachable` reuse, `custom_build_failure` wrapping. |
| 2 [SECURITY] worker lease image hashed one read and built the live path | `agents_for_lease` stages the project through `SessionImageInputs::at(..).confined().stage_project` (bounded, no-follow read; `unresolved` sources now carried on `StagedBuild` for the lease scoping) and keys the lease tag on the staged hash; each agent recipe is read once, hashed (`agent_inputs`, lease-scoped when it copies context) and staged with `stage_agent` (FROM bound to the lease project image id, recipe `.dockerignore` pinned). `images::agent_recipe` is deleted. The no-recipe branch still builds the written default template. Kept: content-keyed tags, `dev.awman.lease-owner`, reservation/intent records. |
| 3 Fail-closed keyed on launch-vs-step | `prepare_session_images` derives fail-closed from its inputs (`setup_root.is_some()` or `SessionImageInputs::pinned`, set for squad task roots); `MissingImages` is `Skip`/`Build`/`BuildMissingOnly` and `BuildTrustingInstalled` is gone. A project-owned or pinned root raises `ImageUnverifiable` in every mode (the workflow `Skip` refresh and the `BuildMissingOnly` step included, which now inspects rather than only asking existence); a repository keeps the WI 0163 warn-and-keep. No per-step re-refresh. |
| 4 `build_if_needed` built without verification for test doubles | On a building runtime a metadata refusal is `ImageUnverifiable`: `InstalledImage::Unchecked`, the existence fallback and the `fresh.is_none()` skip are deleted, and the post-build label check always runs. The non-building default of `AgentRuntimeEngine::inspect_image` stays; Import and Kit runtimes never reach the pass. |
| 5 Build-lease errors were strings | `build_lock`, `load_receipt` and `save_receipt` return `EngineError`: a cancelled wait is `ImageAcquisitionCancelled` (so `rebuild` returns it instead of an `image_stale` warning or `ImageBuildFailed`), lock/receipt I/O is `EngineError::Data`. Ready rows format at the row. |
| N1 blocking preview/publish | `provision_agent_dockerfile` runs `preview_agent_dockerfile` and `publish_in_repo` on the blocking pool; only the download stays async. |
| N2 project image errors flattened | `ProjectAgentImageUnavailable { name, source: Box<EngineError> }` wraps every image failure of a project-owned session (build, staging, import, verification, missing recipe), naming the project and its fix; code, exit 1 and step stage unchanged. Cancellation and non-image errors keep their own form. |

Behaviour changes: a project-owned workflow refresh or step fails with `ImageUnverifiable` where it used to warn and run an uninspected image; a repository launch with an uninspectable image warns instead of failing (the old `Build`-mode squad behaviour is now the explicit `pinned` input); a builtin source build without a base recipe fails as `ProjectDockerfileMissing` instead of a CLI error; a building runtime that cannot report metadata now fails closed. Outside-area edits: `squad/evaluation/image_inputs.rs` (`.pinned()`), `project/agent_launch.rs` and `command/error.rs` (N2); `workflow_preflight.rs` needed no change.


### Image preparation and security audit, round 6 (2026-12-06)

| Finding | Resolution |
|---|---|
| 1 [SECURITY] Project recipe reader followed links in parent components; no Windows reparse protection | `read_setup_file_bounded` is deleted. `image_freshness::RecipeReader` reads confined recipes (and their `.dockerignore`) through `DirBuildContext::open_file` (held root, no-follow every component, reparse-safe, regular file, 1 MiB bound); refusals are `ImageRecipeUnusable { path, source }`. Tests: a parent-component link (`link/Dockerfile`), a linked ignore file, a linked `.awman` and a FIFO are refused on the project-owned and lease paths; a repository still reads its own linked recipes. |
| 2 [SECURITY] `read_agent_recipe` ignored `confined()` | It reads through `SessionImageInputs::recipes()`, which switches on `confines_recipes()`; the lease reads each agent recipe with `inputs.read_agent_recipe` inside its existing blocking closure (a missing one is `AgentDockerfileMissing`). |
| 3 [SECURITY] Link-following preview, `effective_bytes` and readiness hashes | `preview_agent_dockerfile`/`provision_agent_dockerfile` take the root's `RecipeReader`; the preview keeps the bytes it read, so `effective_bytes()` reads nothing; readiness hashes the base through `SessionImageInputs::project_inputs` (the reader staging uses). `project_inputs_from_disk` is a test-only wrapper over the same reader. |
| 4 `ProjectAgentImageUnavailable` incomplete | `EngineError::is_image_failure()` beside the enum replaces the command-layer allowlist and covers `ImageRecipeUnusable` and `AgentRecipeUnwritable`; `workflow_preflight::ensure_agent_image_with_build_output` maps through `agent_launch::image_error`, as launches do; `custom_build_error` no longer wraps a cancellation. Test: build and staging failures are wrapped on the workflow-step and launch entries; cancellation is not. |
| 5 [BUG] Uninspectable base hid the cause | Each unreadable tag is warned about once per pass; when the base cannot be read and the agent image is missing and must be built, the pass returns `ImageUnverifiable` for the base; an installed agent is kept with the warning. |
| 6 Pin did not travel with the session | The pin is the session's `LeaseImageBinding` (set by a squad directory task's preparation, copied to worktree sessions); `SessionImageInputs::for_session` marks such inputs pinned. Its workflow command already skips refresh and only checks CLIs (the refresh and `ensure_agent_image` both stop at the binding); a test now proves it with `images_prepared = false`. No `plan.rs` change. |
| 7 Synchronous publish of downloads | `download_agent_dockerfile` returns the bytes; `provision_agent_dockerfile` publishes rendered and downloaded recipes on the blocking pool; `publish_in_repo` returns `AgentRecipeUnwritable { path, source: RepoTreeError }`. |
| 8 Dead source-build path | `build_source_if_needed`, `PreparedSourceImage` and their test are deleted (the round 5 table's claim that it kept callers is corrected). `ImageBuildSpec` fields are private and only `StagedBuild::spec` makes one; `LeaseImageBuilder::prepare` takes a `&StagedBuild`, and the lease's written default template is `StagedBuild::template`. |
| 9 Nits | `build_if_needed` no longer calls `require_runtime_build` on the executor (the runtime's build checks it on the blocking pool). `prepare_local_image` asks `installed` (fail-closed `ImageUnverifiable`) and `image_identity` on the blocking pool instead of `unwrap_or(false)`/`.ok()`. |

Behaviour changes: agent-writable recipes are refused through a linked parent directory, as FIFOs, or above 1 MiB (agent recipes were bounded at 512 MiB); a repository's agent `.dockerignore` is now read with the same reader as its recipe (an ordinary read); a repository whose base cannot be inspected warns once and fails a missing agent build as unverifiable instead of reporting "it was not prepared"; a project-owned workflow step's image failure is `ProjectAgentImageUnavailable` (exit 1, as before); the builtin local builder fails closed when the runtime cannot say what is installed. Building test runtimes in the component suite now implement `inspect_image` explicitly (an explicit refusal where the journey relies on a repository's warn-and-keep rule).

### Errors and dialogs audit, round 5 (2026-12-06)

| Finding | Resolution |
|---|---|
| [BUG] Relayed CLI hung on the agent-credentials question | The relay answered `AgentAuth` with `Yes`/`No`/`Char('o')`, which `accepts` refused, so the dialog stayed pending. Mount scope and agent auth are now typed like the workflow board: `DialogRequest::{MountScope, AgentAuth}` carry their Layer 2 `Prompt<D>` (`command::prompts::{mount_scope, agent_auth}`, made serializable) and are answered with `DialogResponse::{MountScope(MountScopeDecision), AgentAuth(AgentAuthDecision)}` (the decisions moved to `data::dialog`, re-exported where they were). `accepts` allows exactly the prompt's values plus `Cancel`/`Dismissed`, which answer `default_on_dismiss` (abort, decline once). The CLI (local and relayed) renders the prompt with `pick_from_prompt`; the TUI maps a key through `answer_for_key` (other characters are ignored) and renders the prompt; the web renders its buttons and keys. Headless `cli_defaults` are unchanged. `a_relayed_cli_agent_auth_answer_is_accepted_and_decodes` / `..._mount_scope_...` send each answer across the wire and decode it. |
| Three foreground exit rules | Both runs' `foreground` fields were always `None`, so the code that stored the foreground result was the profile-completion closure, which dropped the provider's exit. The dead branches are gone; a run's finish leaves its `ProviderExit` in an `ExitSlot` the completion reads, and the completion and the daemon's crash recovery (`ProviderExit::Unknown`) both use `automation_exit_code` (session rule, 130 via `CANCELLED_EXIT_CODE`, a failed automation never 0). |
| Two API status/code rules | `ApiError::session_creation`, `command_validation` and `command_admission` are gone; every admission stage uses `from_command_error`, so `missing_required_flag`, `project_not_found` (404) and `project_needs_approval` read the same at admission and in `result.failure`. Admission's own malformed-input refusals (labels, `work_item`) are `InvalidRequest` (400). |
| Board labels and availability in frontends | `WorkflowControlBoardState` carries `title`, `failed`, `choices: Vec<WorkflowChoiceOption>` (choice, label, available, reason) and `dismiss_label` instead of `can_*` flags and reason fields; `control_board_state_with` builds the table (including "Restart failed step" and "Cancel workflow" on a failure board). `WorkflowStepConfirmState::new` adds `title`, `question`, `choices` and `dismiss_label`. The TUI, web and CLI relay render those; the web no longer re-derives availability or ties Pause to `can_dismiss` (Pause is always a choice; the Esc button appears when Esc dismisses). A Rust test round-trips the web dialog fixtures. |
| Internal names in workflow text | The finish, continue and injection refusals and the board's finish reason are worded without `FinishWorkflow`/`LaunchNext`/`ContinueInCurrentContainer`; step status messages use words instead of `Debug`; the run-together doc comments are split. |
| Project codes as strings in the TUI | `project_remediation` matches `ProjectErrorCode` variants; wire codes go through `ProjectErrorCode::from_wire`. |
| UI keys in Layer 2 text | The merge-fix title drops `[y/N]` (the CLI adds it); attach view states drop `Ctrl-\ detaches` (the TUI status bar adds it). |
| `NAME` placeholders | `ProjectUnavailable`, `ProjectNeedsApproval` and `ProjectRevisionConflict` name the project, shell-quoted. |
| Untyped errors on the automation launch path | `ExecutionController::start` returns `DataError`; channel, serialization and foreground-row failures are `DataError`; a rejected dialog answer is `InvalidRequest` (400) instead of `Other` (500). |
| Dead `Char('y')` decoders | Removed from every `YesNo` decoder (`accepts` refuses characters there). |

Behaviour changes: a bare Enter at the CLI mount-scope question aborts (it was "mount the Git root"; the prompt's dismissal default applies, as cli.md requires), and a numbered answer works; an unknown character no longer answers the TUI mount-scope or credentials dialog; board and step-confirm labels match across frontends (the web shows the engine's labels, the TUI's "Cancel to prev" reads "Cancel to previous step" and shows that choice's reason); admission errors that read `400 invalid_request` now carry the command's own code and status (a config-load failure at session creation is 500 `internal`, as in a result); a foreground automation run that exited nonzero stores that code.

### Launch cancellation, squad handover and admission I/O, round 6 (2026-12-06)

| Finding | Resolution |
|---|---|
| 1 [BUG] Single-agent launch ignored cancellation through Prepare | `prepare` takes the invocation's `cancel` and checks it before its first step and between steps (`launch::check_cancelled`); image readiness and credential resolution race it (`tokio::select!`, biased to the cancel). `AgentEngine::ensure_agent_image` / `ensure_available_for_session` take a `CancellationToken`: a fired token refuses up front, the import path's preparer gets it (`with_cancel`) and the build path runs `image_freshness::prepare_session_images_until` (its preparer `with_cancel`; `prepare_session_images` delegates with a fresh token). `launch::ensure_image` returns `Aborted` on a cancel (and maps a cancelled acquisition to `Aborted`); `prepare` shows the shared `cancelled_message` once and the tail undoes worktrees, leases and profile. The authoring runner and spec drafts pass their cancel too. Workflow image preparation takes the run's token too (corrected in round 8: this row first said steps pass a fresh token because their preparation is dropped on cancel, but an API cancel fires the token and waits, it never drops the future). |
| 2 Squad handed its workflow over by re-reading the file | The evaluator builds the `ExecWorkflowCommand` its generated workflow runs as before admission (`workflow_command`) and admits through `ExecWorkflowCommand::run_admission` (the one constructor, `admission(&flags, access())`), so admission inputs agree by construction. `CallerAdmission` replaces `Workflow::load`: the command runs `caller.workflow` (the path only names worktree and state), with no equality check and no fallback; without a caller the file is read off the executor. Directory-task pinned images are handed over with `with_lease_images` (their CLI check stays, `images_prepared: false`); `images_prepared` is `true` for the other branch (it was `admitted.is_none()`, always true there). ACP warning once and no double refresh kept. |
| 3 Definitions resolved on the executor | `AgentDefinitions` (resolved together on the blocking pool by `WorkflowAdmission::definitions` / `launched_definitions`) feeds `check`, `check_dynamic` and `policy` (which now takes the definition). `validate_generated_workflow` is async; `load_generated_workflow` (file read and definitions off the executor) and `admit_generated_workflow` split it for the dynamic repair loop, which holds its frontend's lock only for the admission. The dynamic leader's policy uses its worktree session's definition resolved off the executor; squad uses the admitted one. Discovery filtering (`filter_available_agents`) in squad `run_pool` and dynamic `fresh_dynamic_preflight` runs on the blocking pool; `import_task_agent_image` takes the definition `prepare_task_images` resolved. The step factory still resolves its step's definition once for its own session (settled). |
| 4 Squad leader resolution was a second, weaker rule | `SquadDefaultLeader::parse` parses the effective `workflows.dynamic.defaultLeader` once through `workflow_preflight::parse_default_leader` (shared with `resolve_leader_model`; `DefaultLeaderInvalid` now carries the `key` it names in its fix). `resolve_leader` validates the task agent (`SquadTaskAgentInvalid`, fix `awman squad edit <task>`), refuses no leader as `SquadLeaderMissing` (fixes `awman squad edit`, `awman config set workflows.dynamic.defaultLeader …`, `awman config set agents.default …`), and looks the model up in `agentsToModels` case-insensitively. `run_pool` reuses the parsed leader for directory-task candidates and dedups case-insensitively. The finding's `squad.defaultLeader` is a removed key (it maps to `workflows.dynamic.defaultLeader`), so the errors name the live key; `SquadAgentImageNotPrepared` and the pool label now name `workflows.dynamic.agentsToModels` and `agents.default` likewise. |
| 5 Squad image errors flattened | `SquadImagePreparationFailed { error, build_log }` wraps a preparation failure that produced a build log, delegating exit, HTTP status, stage and code to the wrapped error (a cancelled, unverifiable or failed build and `ProjectAgentImageUnavailable` keep their type). The context mismatch is `SquadTaskContextMismatch`; a refused legacy-recipe migration is `SquadLegacyRecipesRefused` (fix `awman squad trigger <task>`). |
| 6 Queued commands' third cancelled-run exit rule | `QueuedCommandResult::cancelled` applies `session_exit_code_of(exit.filter(nonzero), true)`: an agent's own nonzero exit is kept, anything else is 130; `outcome = cancelled` and `failure.code = cancelled` unchanged. The pre-run seed is `CommandError::Aborted`. |
| 7 Work item staging order | `frozen_work_item_context` gives the resume question its key without staging; static and dynamic runs both stage the input (`prepare_frozen_work_item_input`) after admission and the prerequisite step, never under `--check-prerequisites`. |

Behaviour changes: a chat or `exec prompt` cancelled before or during preparation stops at once with one `cancelled` warning and exit 130 (a pre-cancelled launch now creates no worktree at all); a queued command cancelled after its agent exited nonzero keeps that exit code; a squad run whose `workflow.toml` changes after validation runs the validated workflow; squad leader, image-preparation and legacy-recipe failures carry their own codes instead of `internal`; a squad task agent with an invalid name or no leader fails with a typed error naming its fix; a dynamic run no longer stages a remote work item before its resume question or under `--check-prerequisites`.

Outside-area edits: `engine/agent/mod.rs` (`ensure_agent_image`/`ensure_available_for_session` take `cancel`; `import_agent_image` and `build_agent_image` pass it), `engine/agent/image_freshness.rs` (`prepare_session_images_until`), `command/commands/workflow_preflight.rs` (`ensure_agent_image_with_build_output` passed a fresh token, its error mapping untouched — round 8 gives it the run's; `import_task_agent_image` takes the definition), `command/error.rs` (new variants, `DefaultLeaderInvalid.key`).

Tests: `a_launch_cancelled_during_image_preparation_stops_at_once_and_undoes_its_worktrees` (component), `a_caller_admitted_workflow_is_not_admitted_or_prepared_twice` (extended: run admission, file changed after admission), `squad::evaluation::leader_tests` (typed `defaultLeader`, fallbacks, case-folded model, logged-failure class), `squad_image_inputs` (typed build failure and legacy refusal), `cancelled_result_tests` (queued cancel exit rule).

### One prompt model and Ctrl-C, round 6 (2026-12-06)

| Finding | Resolution |
|---|---|
| 0 Agent-credentials consent deleted | It never had a production caller. Removed `AgentAuthFrontend`/`ask_agent_auth_consent` (every impl and test double), `prompts::agent_auth`, `DialogRequest::AgentAuth`, `DialogResponse::AgentAuth`, `AgentAuthDecision`/`AgentAuthState`, `HeadlessDefaults::agent_auth_consent`, the TUI dialog and its `AwmanState::AuthDialog` status, the web dialog, types, fixtures and `dialog.agent_auth` matrix row. `AgentLaunchFrontend` loses that supertrait. `RepoState` held only `autoAgentAuthAccepted`, so `state.json`, `EffectiveConfig::repo_state` and the `config show` state section are gone too (`auto_agent_auth_accepted` is listed as removed). Credential injection is unchanged: `AuthEngine::resolve_agent_auth` never asked. |
| 1 Ctrl-C answered a local prompt with its default | `per_command::helpers` reads every line through one `Input` (`Line`, `Dismissed`, `Eof`, `Interrupted`); `Interrupted` (Ctrl-C, or a token already cancelled) is `CommandError::Aborted` (130) in `read_line`, `yes_no_required`, `read_multiline` (never the lines typed so far), `pick_numbered`, `read_key_choice`, `read_secret_line` and `press_key`. Esc is the dismissal; Ctrl-D and a closed stdin are the end of input; piped stdin is read line by line. No `is_err() → default` or `let _ =` read remains. |
| 2 Prompts that bypassed the input path | Queue checkout, `init`'s work-items questions, the resume questions, `confirm_resume` and the board read through `helpers`. The countdown's detached `stdin.lock()` reader and `yolo_stdin_rx` are gone: each tick reads pending keys from the same key source (`helpers::pending_key`), so nothing reads stdin after it. |
| 3 Four Ctrl-C rules in raw-mode loops | One key source (`helpers::next_key` over a `KeySource`): Ctrl-C cancels the token and is `Aborted` for the line editor, the secret reader, the prerequisite summary (`press_key`, Esc now the prompt's dismissal) and the queue picker (`read_keys`; Esc is `Ok(None)`, and `pick.rs` stops with `Aborted`). `RelayInputGuard`, `relay_interrupted` and `interrupt_relay` are gone; a relayed dialog nests `InputInterruptGuard`. |
| 4 Three prompt models | `command::prompts::{pre_worktree_uncommitted, commit_message, existing_worktree, post_workflow_action, merge_mode, worktree_commit_before_merge, dirty_merge_target, merge_fix_launch, worktree_cleanup, engine_capacity, workflow_resume, dynamic_resume_unavailable, confirm_resume, replace_aspec, run_audit, create_dockerfile, queue_checkout, yolo_countdown}` each choose `default_on_dismiss`. The instance frontend renders them with `pick_from_keyed_prompt` (and `ask_text_prompt`), the CLI with `pick_from_prompt` (and `ask_text_prompt`); both decode through the prompt, and the CLI's `read_key_choice` is shared with the relay. `PreWorktreeChoice`/`DirtyMergeTargetChoice::decide` turn a choice and its message into the decision. `EXISTING_WORKTREE_KEYS`, `DIRTY_MERGE_TARGET_KEYS`, `existing_worktree_prompt_line` and the other title/body constants are deleted. Headless answers are unchanged. |
| 5 CLI workflow board | The CLI shows `prompts::workflow_control_board` (moved from the instance frontend, which now calls it too) and, for `simple_advance`, `prompts::workflow_step_confirm` (moved from `WorkflowStepConfirmState::new`), under `WorkflowChoice::key`, with unavailable choices and reasons listed; `workflow_choice_for_key` → `prompts::board_action`/`step_confirm_action` decode exactly as the TUI and relay do (so `RetryFailedStep`, `restart_unavailable_reason` and `simple_advance` apply). An unknown answer is asked again; Esc/Enter is the board's dismissal. The relay uses the same reader. Container unbind/rebind, the menu erase and Dismiss returning to the container are kept. The CLI also answers `ask_parallel_group`. |
| 6 Esc on the commit message committed | A dismissed commit message is `None`: `ask_text_prompt` resolves only a submitted text, and `worktree_commit_before_merge` asks `y`/`n` first in every frontend. The CLI text no longer claims "empty to skip". |
| 7 Clipped mount-scope hint | One keyed renderer (`misc::render_keyed`) for mount scope and `Custom`: height = `Paragraph::line_count` at the inner width + the frame, so the Esc hint is always on screen (`TestBackend` contract at three sizes). |
| 8 Web mount-scope keys | The `g`/`c` bindings, their actions and `mountScope()` are gone; keys come from `r.prompt.choices`, case-sensitive; the help sheet lists the open question's own keys (`promptKeys`). Matrix rows re-pointed to "the prompt's keys / Esc". |
| 9 Queue checkout could not abort | `confirm_queue_checkout -> Result<CheckoutChoice, CommandError>`; `prompts::queue_checkout` dismisses to `FreshClone`; headless is `HeadlessDefaults::queue_checkout`; `pick.rs` releases the lease when the question is aborted. |
| 10 `Custom` had no `dismiss_label` | `DialogRequest::Custom.dismiss_label` is filled from `default_on_dismiss`; the TUI hint, the web button and the CLI print it. The prerequisite summary gains a `q` Cancel choice, so its dismissal is named by the prompt. The web-fixture test round-trips every request and answer and checks the kind sets (the `config_show` fixture and web type gained `project`/`project_writable`). |
| 11 Nits | `init`'s `map_err(Other)` is `?` (`EngineError::from`); the `new agent`/`new skill`/`remote` lines named in the audit already propagate typed errors at this commit. `new skill` refuses an over-long name right after the title, as `InvalidArgumentValue`. `attach` and `agents --watch` end on a child of the CLI interrupt token and keep only SIGTERM/SIGHUP. An instance dialog answered `Interrupted` is `Aborted`. |

Behaviour changes: Ctrl-C at any CLI question exits 130 (it answered Decline/CreateNew/UseLastCommit/committed); in the CLI an empty answer is the dismissal and a typo is asked again; existing-worktree recreate is `n` everywhere (was `R` locally); local CLI init, ready and resume questions use Layer 2 wording; Enter at ready's Dockerfile question no longer creates it (`y` does); the CLI board uses Layer 2's keys (`>`, `v`, `^`, `<`, `f`, `r`, `p`, `a`); the CLI countdown keys are `n` and `c`; queue picker Esc exits 130; `config show` has no state section; the web mount-scope keys are the prompt's (`r`/`c`/`a`).

### Dismissal labels, web Enter and one HTTP status per code, round 8 (2026-12-06)

| Finding | Resolution |
|---|---|
| 1 Frontends invented the Esc label when dismissal aborts | `command::prompts::ABORT_LABEL` ("Cancel") and `prompts::dismiss_label(&Prompt<D>)` (the dismissal answer's label, else `ABORT_LABEL`) name Esc for every prompt, including new ones. `DialogRequest::Custom.dismiss_label` and `ReviewRequest.dismiss_label` are `String`; `ReviewRequest::new` takes the label and `prompts::review_request(prompt, body, gated_keys)` replaces `ReviewRequest::question` (agent trust and host-command reviews now show "Decline", the prompt's dismissal, instead of "cancel"; the image-source review passes `ABORT_LABEL`). The TUI (`misc::render_keyed`, mount scope, `render_review`), web (`custom`/`review` buttons) and CLI (`read_key_choice`, `press_key`) fallbacks are gone, and the CLI always prints `[Esc] <label>`. `read_key_choice` takes `empty_dismisses` separately: the local CLI passes `default_on_dismiss.is_some()`, the relay `helpers::dismissal_answers` (the label is one of the choices), so an empty line still never aborts. The label is computed by a Layer 2 function rather than stored on `Prompt`: Layer 0 cannot name a Layer 2 constant, and a function needs no change to `Prompt::new` call sites. Web types, the fixture and the Rust round-trip test are updated. |
| 2 Web Enter ignored a Review's Enter choice | `submit()` sends `char('\n')` when a `custom` or `review` request offers `'\n'` (a gated one only once the body has been read); a single-key `custom` still takes Enter; a multi-key `custom` without `'\n'` still requires its letter. `promptKeys` lists the `'\n'` choice as `Enter`. |
| 3 One code, two HTTP statuses | `CommandError::project_code()` maps `ProjectAgentImageUnavailable` (exit 1 and stage `step` kept), so it is 422 like the project code, and `code()` derives it from `project_code()`. The new test also found `invalid_request`: `ProjectErrorCode::InvalidRequest` was 422 while every other `invalid_request` is 400; it is 400 now, as the API docs state. `http_status_tests` asserts every constructed `CommandError` whose `code()` parses as a `ProjectErrorCode` reports that code's status. |
| 4 Stale doc comments | `config.rs` no longer mentions a `state` section; `data_paths.rs` describes `data/repos/<hash>/` as per-repo state (agent profiles) instead of `state.json`. |

Behaviour changes: Esc on a question whose dismissal aborts reads "Cancel" in the TUI (was "cancel") and is now listed in the CLI; agent-trust and host-command reviews name Esc "Decline"; in a relayed CLI agent-trust review an empty line now declines (its dismissal answer) instead of asking again; web Enter answers a prerequisite question's Enter choice; `project_agent_image_unavailable` is HTTP 422 (was 500); a project `invalid_request` is HTTP 400 (was 422).

### Leader board, workflow image cancellation and squad settings, round 8 (2026-12-06)

| Finding | Resolution |
|---|---|
| 1 [BUG] Ctrl-C at the dynamic leader's board read as Esc | `show_leader_control_board` returns `Result<Option<LeaderDriveOutcome>, CommandError>` through one mapping (`leader_board_outcome`). A board read that fails (the CLI answers Ctrl-C with `Aborted`) ends the drive as a stop (`LeaderEnd::Stop(Err(..))`): the leader is stopped through the shared stop step and reaped, then the run ends with that error (130 for Ctrl-C), as the static engine's board does. Esc/Dismiss keeps the leader running and the frontend rebinds its PTY; advance, restart, pause and abort are unchanged. |
| 2 [BUG] API cancel did not stop workflow image readiness | `workflow_preflight::{ensure_agent_image, ensure_agent_image_with_build_output, refresh_stale_workflow_images, prepare_workflow_images_at}` and `WorkflowPreflightPlan::prepare_images` take a `CancellationToken`; `start_prerequisites` passes the run's (`self.cancel`). The engine stops builds with it (`prepare_session_images_until`), and one race (`until_cancelled`, biased to the cancel) ends a step with `Aborted`, so a cancel during the refresh or a build returns at once. `prepare_images` returns `Aborted` before each image and never wraps it as `WorkflowPrerequisitesUnresolved`; `image_error` still never wraps a cancellation. Squad passes a fresh token (commented: `squad cancel` drops the evaluation's future). The `images_prepared` skip, lease pins, `image_error` mapping and squad's per-build logs are kept. The round-6 row is corrected. |
| 3 [BUG] Squad's fixes named config it never reads | `SquadLeaderMissing` names `awman config set workflows.dynamic.defaultLeader <agent::model> --task <task>` and `awman config set agents.default <agent> --task <task>` (`--global` for every task); `SquadAgentImageNotPrepared` names `… agentsToModels.<agent> <model> --task <task>`. `DefaultLeaderInvalid` drops the constant `key` for `fix`, and its `origin` is the layer that set the value (`Layer::describe`): a squad task's fix is `--task <task>`, a dynamic run's the layer's own flag (`--global`, `--repo`, `--project <name>`), and an environment or `--set` value names that instead. The docs no longer say squad inherits guidance from the repository file. |
| 4 [DESIGN] Squad never attributed a refused leader | `resolve_leader` returns `LeaderSource` (task, `defaultLeader`, session default); `run_pool` keeps the configured leader's `LeaderOrigin` on `RunPool` when it chose the leader, and `check_dynamic` attributes the refusal (`LeaderConfigured`, whose `fix` names `--task` and `squad edit` for squad, `--leader` for a dynamic run). The false comment is gone. Precedence, `SquadTaskAgentInvalid` and `SquadLeaderMissing` are kept. |
| 5 [DESIGN] Squad resolved its leader and pool by its own rule | `run_pool` reads `workflows.dynamic` from the task session's effective config (task file over the repository or directory file and the global one, under env) with the dynamic run's rules: `configured_default_leader` (shared with `resolve_leader_model`, replacing `SquadDefaultLeader`) and `agents_section_for_leader`. `EvaluationRequest.{agents_to_models, default_leader}` and the scheduler's copies are gone. Squad's `MissingDockerfilePolicy::Fail` for a global map was not a spec decision, so squad now uses the dynamic policy. Task agent/model winning, case-folded model lookup, guidance (still the scheduler's global + task merge) and directory-task candidates are kept. |
| 6 [DESIGN] Test-only second hand-over | `LocalTaskEvaluator::execute_generated_workflow` is deleted. The component test drives the hand-over through the helpers a run uses (`workflow_command`, `run_workflow_command`, now public). |
| 7 [NIT] Canonicalize on the executor, `None == None` matched | `same_directory` resolves both paths on the blocking pool; both must resolve, and a failure is `SquadTaskContextMismatch` (task directory vs image context, and the recipe prompt's workspace check). |
| 8 [NIT] Stray doc comment | Deleted the "Offered resume points…" lines before `CallerAdmission`. |
| 9 [NIT] Leader failures were `Other` | `DynamicLeaderAborted`, `DynamicLeaderFailed { reason }`, `DynamicLeaderExited { code }`: exit 1, stage `step`, codes `dynamic_leader_aborted`/`_failed`/`_exited`, HTTP 500; the last two name `awman exec workflow --dynamic --leader <agent::model>`. |
| 10 [NIT] Interview parsed `defaultLeader` by hand; stale comments | `collect_agent_pool` uses `LeaderSpec::parse(..).ok().map(|s| s.agent)` (an unparsable value skips step 2). Comments naming `squad.defaultLeader`/`squad.agentsToModels`/`squad.guidance` now name the `workflows.dynamic.*` keys. |

Behaviour changes: Ctrl-C at the dynamic leader's board stops the leader and exits 130 (it kept the leader running with an unbound PTY); a failed board read stops the leader and fails the run; leader abort, failure and silent exit report typed codes instead of `internal`; an API cancel during a workflow's image preparation stops its builds and ends `Aborted` at once, and a pre-cancelled workflow now stops there, before any worktree is made; a squad run reads its leader and agent pool from a Git-backed task's repository file too (task file still wins), and a global pool agent with no Dockerfile in the repository is skipped with a warning instead of failing the run; a squad leader refused because of `defaultLeader` says so; squad's config fixes name `--task <task>`; a task workspace or image context that does not resolve is `SquadTaskContextMismatch` (two unresolvable paths compared equal).

Outside-area edits: `command/error.rs` (new `DynamicLeader*` variants; `DefaultLeaderInvalid.fix` replaces `key`; `LeaderConfigured.fix`; squad fix texts), `engine/squad/{evaluator,scheduler}.rs` (request fields removed), `command/commands/squad/gateway.rs` (comment), `tests/component/command/project/prelaunch_worktrees.rs` (the pre-cancelled workflow test now asserts nothing is created).

Tests: `dynamic::leader_board_tests` (Ctrl-C is `Aborted`/130, a failed read propagates, choices unchanged), `workflow_preflight::image_contracts::stale_images::a_cancelled_run_stops_workflow_image_preparation_with_aborted` (cancel mid-refresh and before a build), `squad::evaluation::leader_tests` (layer-named `DefaultLeaderInvalid` with `--task`/env fixes, `LeaderSource`, attributed refusal, unresolvable directories), `squad_image_inputs::a_configured_pool_prepares_its_agents_from_the_first_run` (pool from the task file), `squad::prerequisites::generated_directory_workflow_reaches_teardown_without_prerequisite_warnings_or_caller_grants` (production helpers), `prelaunch_worktrees::a_cancelled_workflow_leaves_no_worktrees`.

### Image recipes and preparation, round 8 (2026-12-06)

| Finding | Resolution |
|---|---|
| 1 [SECURITY] Repository recipes read through links | `read_optional` is deleted. `RecipeReader::read` reads every root through `read_in_root` → `DirBuildContext::open_file` (held root, no-follow, reparse-safe, regular file, `MAX_RECIPE_BYTES`, `ImageRecipeUnusable`). A repository (agent-writable: mounted read-write) canonicalizes its root and resolves links lexically (`resolve_in_root`: relative targets from the link's directory, absolute ones only below the root, `..` never above it, at most 40 links), then opens the link-free result no-follow; a link or configured path out of the root is refused. A confined root still follows no link. design.md and security.md now state one rule. Tests: `repository_recipes_follow_links_only_inside_the_root` (in-repo relative, absolute and linked-directory recipes work, including a full build; relative, absolute and `..` links out, a linked parent, a configured path outside, a linked root `.dockerignore`, a FIFO and an oversize recipe are refused; refusals never echo contents; a dangling in-repo link is missing); the round 6 confined test now expects a repository's linked `.awman` out of the root to be refused. |
| 2 [SECURITY] Ignore policy hashed from one read, built from another | `RecipeReader::read_recipe` returns a `Recipe` (bytes + `IgnorePolicies { root, recipe }`, both read once through the same reader). `project_inputs_with` / `agent_inputs_hash_with` hash through `WithIgnorePolicies`, which answers the two ignore paths from those bytes (same manifest entries as before for a regular non-executable file); `agent_inputs_hash_in` is deleted. `SessionImageInputs::{read_agent_recipe, agent_inputs, stage_agent}` and `PinnedRecipe::stage` take the `Recipe`; staging always writes `IgnorePolicies::effective()` (recipe-specific, else root, else empty) as `<staged>.dockerignore`. Readiness previews hash the previewed bytes with policies read by `RecipeReader::with_ignores`. Tests: `the_staged_ignore_policy_is_the_hashed_one` (empty policy staged when none; root policy staged and hashed from one read; a later root edit changes neither the staged file nor the build's inputs; recipe-specific precedence; agent recipe likewise; a recipe without COPY sources keeps `agent_inputs_hash`). |
| 3 [SECURITY] Fallback re-read in the stale warning | The `std::fs::read(project_dockerfile)` + `project_inputs(..)` fallback is deleted. `prepare` resets `last_build_inputs`/`last_installed_inputs` per request; `ImageStaleWarning.expected_inputs` is `Option<String>` (omitted when unknown). Warn-and-keep and the Warn build row are unchanged. Test: `a_build_that_fails_before_staging_warns_without_reading_the_recipe` (FIFO base recipe → `Warn`, import `Done`, one warning with `expected_inputs: None`, no hang). |
| 4 [SECURITY] `ready --refresh` customised check | Reads through the preparer's `RecipeReader` on the blocking pool; `ImageRecipeUnusable` is shown as a warning and counted as customised (the usual warning follows); missing is not customised. The Dockerfile presence check uses `tokio::fs::symlink_metadata`. Test: `refresh_audit_does_not_hang_on_a_fifo_dockerfile`. |
| 5 [DESIGN] Synchronous, fail-open `image_exists` in `prepare` | Every `image_exists` in `AgentImagePreparer::prepare` (check-only, pinned default, unconfigured-source keep, SessionSetup warn-and-keep) is `self.installed(&tag).await?` (blocking pool, `ImageUnverifiable`); the check-only `image_matches_source` also runs on the blocking pool. Pinned-default refusals, keeping an unconfigured image and SessionSetup warn-and-keep are unchanged when the lookup answers. |
| 6 [NIT] Unbounded download | `read_capped` reads the body in chunks and refuses a `Content-Length` or body over `MAX_RECIPE_BYTES`; `finish_download` treats that like a network failure (bundled template, else `AgentDockerfileDownloadFailed`). Test: `an_oversize_download_falls_back_like_a_network_failure`. |
| 7 [SECURITY] Build context root opened no-follow from `/` | A repository under a linked path (macOS `/tmp`, a linked workspace) hashed its `COPY` sources as `Unreadable`. `RecipeReader::context_root` resolves the root once per recipe: a repository's is canonicalized, a project-owned or lease root is used as given (no link followed anywhere in its path). `Recipe` carries it as `context`; `read_project`, `agent_inputs` and `default_project` hash through `Recipe::build_context`, and `staged_request` sends the same directory as the build context (a project-owned root keeps `for_setup_root`). `read_in_root` takes the resolved root instead of canonicalizing per file. Test: `a_repository_under_a_linked_parent_hashes_its_copy_sources` (the copied file is hashed, a change to it changes the project and agent hashes, both staged builds' context is the canonical root, a confined root through the same link is refused). |
| 8 [SECURITY] Classic Docker builder ignores the staged policy | `ContainerCli::build_command` sets `DOCKER_BUILDKIT=1` over the inherited environment for every Docker runtime build (runtime builds, worker lease builds); Apple sets nothing (`container build` is BuildKit). A failed Docker build whose `docker buildx version` fails is `BuilderFailure::BuildKitUnavailable` (names the Docker Buildx fix). The builtin local builder's Docker commands set the same variable and its legacy path is deleted: no buildx is `BuildKitUnavailable` before any build (`DockerBuildPath` removed; it always runs `docker buildx build`). Tests: `source_docker_builds_refuse_without_buildkit_whatever_the_environment_says`, `a_docker_cli_without_buildkit_refuses_the_build_with_the_fix`, and `docker_and_apple_build_labels_inspect_filter_and_remove_images` (parent `DOCKER_BUILDKIT=0`, the build call sees `1`). |
| 9 [NIT] Synchronous presence checks in `ready` | The `aspec/`, config and Dockerfile presence checks use `tokio::fs::symlink_metadata` (a link is present, not followed). The worker's agent-recipe presence check in `provision` likewise. |
| 10 [CONSISTENCY] Default template hashed through the live tree | `RecipeReader::default_project` hashes (and `SessionImageInputs::stage_default_project` stages) awman's template with ignore policies read by the reader; `default_project_inputs` returns `Result` and is used by readiness and the builtin source pass. A worker lease without a project recipe builds a staged copy (with `<staged>.dockerignore`) instead of a template written to its private directory; `StagedBuild::template` is test-only (`unstaged`). The template hash is unchanged. |
| 11 [SWEEP] Remaining host reads | No engine or image-prep read of a setup-root or checkout file that feeds a build, hash, label, preview or audit bypasses `RecipeReader`/`DirBuildContext`. Left: `init` presence checks (`config.json`, `aspec/`; they decide prompts and writes, not build inputs), `resume_project` fingerprints (command layer, project setup, already no-follow through `DirBuildContext::open_file`), `freshness::runtime_store_key` (reads `~/.docker/config.json`, not a setup root), context-overlay `AGENTS.md`/agent config handling in `engine/agent/mod.rs`, `provision`'s `info/exclude` append (Git common dir, not a build input). |

Behaviour changes: a repository recipe or `.dockerignore` that is a link out of the repository, a FIFO, a directory or over 1 MiB, and a `runtime.dockerfile` outside the repository, now fail as `build recipe … cannot be used` (they were read as ordinary files); in-repo links still work. Every staged build carries a `<staged>.dockerignore` (empty when the root has no policy), so a root `.dockerignore` created or edited after hashing no longer reaches the build. An image's inputs hash changes once where an ignore file was a link or executable (now hashed by its content as read). `image_stale.expected_inputs` is omitted when a build failed before staging. A failed image lookup during import-runtime preparation is `could not verify image` instead of "not installed". An oversize downloaded agent recipe falls back to the bundled template.

Outside-area edits (minimal): `command/worker/provision.rs` (passes the `Recipe`), `command/commands/squad/evaluation.rs` (logs the optional `expected_inputs`), `command/commands/workflow_preflight_contracts.rs` (two assertions on the optional field), `tests/component/engine/project/image_identity.rs` (the base's staged empty policy), `engine/init/contracts.rs` (a directory recipe is `ImageRecipeUnusable`).

### Prompts and Ctrl-C, round 8 (2026-12-06)

| Finding | Resolution |
|---|---|
| 1 TUI Ctrl-C took a command question's default | `key_handler/tab.rs`: Ctrl-C (`CloseTabOrQuit`) at any command dialog sends `DialogResponse::Interrupted` and clears it, so `ask_dialog` returns `Aborted`; it no longer routes non-`Review` dialogs to `dismiss_dialog`. Esc stays the dismissal; `SquadActionConfirm`, the board's own Ctrl-C and quit/close-tab outside command dialogs are unchanged. Contract: `ctrl_c_at_a_command_question_aborts_instead_of_answering`. |
| 2 Relayed lists answered for the user | `helpers::pick_numbered` has no default: an empty line or Esc dismisses, a typo is asked again. The instance `pick_from_prompt` (a `KindSelect` that dropped the body and dismissal label and fell back to the default) is deleted; init's Dockerfile question, `new spec`'s kind and the squad workspace and mount-scope steps use `pick_from_keyed_prompt`. The queue's work-item picker is a `ListPicker` titled `prompts::QUEUE_ITEM_PICKER_TITLE`, so TUI/web arrow navigation stays. No producer sends `KindSelect` now; the variant and its TUI/web renderers were later removed by WI 0142. |
| 3 Browser-link approval bypassed `helpers` | `prompts::browser_link_approval(&BrowserLinkRequest)` carries every fact in its body; `y` approves, dismissal is deny. `CommandFrontend::confirm_browser_link(&Prompt<bool>)` (default deny); the CLI refuses a non-terminal stdin, then reads through `pick_from_prompt`. `link` asks it off the executor (`spawn_blocking`). Ctrl-C is `Aborted` and no decision is posted. |
| 4 `ready` image-source questions were a second prompt model | `prompts::{image_source_kind, image_source_field, image_source_scope, image_source_builder, image_source_save}` (request text made control-free) are sequenced once in `commands::ready::source_questions::ask` over a `SourceQuestions` renderer: the CLI's `pick_from_prompt`/`ask_text_prompt`, the instance's `pick_from_keyed_prompt`/`ask_text_prompt` and a `Review` for the preview. `ReadyFrontend::ask_image_source` returns `Result`; an interrupt is `Err(Aborted)` and `ready` stops. `ImageSourceAnswer::{Cancelled, Eof}` are gone (dismissal and ended input are `LeaveUnconfigured`). `ready_source_prompt.rs`, `ready_source_dialogs.rs` and `helpers::read_input_line` are deleted. |
| 5 CLI owned wording | `prompts::{clean_confirm, delete_task_dir, squad_non_git_workspace, squad_parent_directory_workspace, squad_use_global_config, squad_replace_overlays, squad_replace_agent_pool, existing_dockerfile_path, work_items_dir, work_item_template}` are rendered by both frontends. Interview yes/no prompts have no dismissal answer (no Enter-default; Esc aborts). Headless rows and clean's refusal without a terminal are unchanged. |
| 6 Dismissing init's Dockerfile question created a file | `prompts::dockerfile_setup` dismisses to `Skip`; an empty or dismissed path after "use existing" decides `Skip` through `DockerfileSetupChoice::decide`. The headless row stays `CreateNew`. Contracts: CLI and instance dismissals decide `Skip`, init with `Skip` writes no `Dockerfile.dev`, headless still `CreateNew`. |
| 7 UI key in the commit-message body | Body is "Leave empty to keep the suggestion."; the CLI's `ask_text_prompt` prints the title once and names its own dismissal ("Esc dismisses"). |
| 8 Output-dir I/O on the executor | `launch::prepare` clears the outputs directory through `launch::off_executor`. |
| 9 CLI board left the PTY unbound | `workflow_frontend_marker`: a board read that fails with anything but `Aborted` rebinds a bound container before returning (`rebinds_after`), and `RetryFailedStep` keeps the container like Dismiss (`resumes_container`), so its PTY is rebound after a retry. |

Behaviour changes: Ctrl-C at a TUI command question stops the command (it gave the dismissal answer); a relayed numbered list no longer picks row 1 on Enter or a typo; TUI/web init Dockerfile, `new spec` kind and squad workspace/scope questions are keyed dialogs with a body (were lists); browser-link approval asks again on a typo and Ctrl-C sends no decision (was "Denied."); image-source questions use keys (`1`–`4`/`l`, `r`/`g`/`l`, `y`/`n`, `s`/`n`), Ctrl-C stops `ready` (it continued) and a dismissed builder question leaves the builder off; dismissing init's Dockerfile question skips it (it created `Dockerfile.dev`).

Rows 7–11 behaviour changes: a repository under a linked parent now hashes its `COPY`/`ADD` sources (its project and agent inputs hashes change once, so those images rebuild once) and its builds are sent the canonical root as their context; Docker builds always run with BuildKit (`DOCKER_BUILDKIT=1`, whatever the user's environment), a Docker CLI without buildx fails with `cannot build with BuildKit` instead of using the classic builder (the builtin local builder no longer falls back to it); a repository without a recipe whose `.dockerignore` is a link out of the repository, a FIFO or oversize now fails its default-base comparison as `build recipe … cannot be used`; a worker lease's default project build is staged under the data home. Outside-area edits: `command/worker/provision.rs` (staged default template, async recipe presence check), `engine/container/{process,host_cli_backend,docker}.rs` (BuildKit), `engine/error.rs` (`BuildKitUnavailable`), `tests/component/engine/container.rs`, `tests/component/daemon/init_api.rs` (its fake Docker answers `buildx version`).

### Manual testing: pulled skill libraries, round 8 (2026-12-06)

| Finding | Resolution |
|---|---|
| 1 [BUG] `skill(kpsh)` left none of a pulled library's skills visible to the agent | Pre-existing on `main`, not a WI 0165 regression. A Default session mounted the library's skill root as one directory at `<native>/<library>` (`/root/.claude/skills/kpsh/<skill>/SKILL.md`), and a named project staged library skills as `<library>/<skill>/` in its carrier. Agents discover skills only at `<native>/<skill>/SKILL.md`, so none were found. `skill(LIB/SKILL)` was nested the same way. `OverlayEngine::skill_overlays_for_with_env` now resolves each request to individual skills (`named_skill_sources`, `skill_children`, `checked_skill`) and mounts each one read-only at `<native>/<skill>`, from the canonical path its confinement check approved (the library directory for library skills, the global directory for hand-authored ones). `SkillDirs::resolve` stages library skills at `<skill>/` for named projects. A skill name delivered by two different sources is refused with `skill name collision`, never shadowed. A selected project skill still replaces a same-named global skill. |
| 2 [BUG] A skill nested in the settings mount could be hidden | `build_run_argv` emitted overlays in host-path order, so a skill under `/Users/...` came before the agent's settings copy under `/private/var/...`. The Apple runtime applies mounts in argv order, so the later parent mount hid the skill. Docker sorts mounts itself. Overlays are now emitted parent-first (sorted by destination). Default sessions also run `prepare_nested_skill_mount`, as named projects do: it creates each skill's mount point inside the private settings copy and refuses an overlapping non-private mount. |
| 3 `skill(*)` exposed `.library` and dropped named libraries | `skill(*)` mounted the whole global directory, including the managed `.library` tree, which agents that scan recursively could discover. It also discarded named references, so `skill(*)` together with `skill(LIB)` lost the library. `skill(*)` now mounts each hand-authored skill individually, and named library references are still delivered alongside it. |
| 4 An agent without a skills directory dropped skills silently | Default launches only logged a warning. They now refuse with `skill_delivery_unsupported`, naming the agent and the fix, as named projects already did. A `skill(*)` with no global skills is still a no-op. |
| 5 [BUG] Ctrl-W did not reopen a dismissed end-of-workflow board (TUI, daemon backend, `--dynamic`) | Pre-existing on `main`, not a WI 0165 regression. The daemon's `TabRelay` (`command/instance/relay.rs`, `EngineAttached`) dropped the whole event, including the command-wide workflow request sender, when the launch it was attached under no longer had a window. A dynamic run's engine attaches its sender after the leader's container has exited, so the relay kept the leader's sender, whose receiver nobody polls once the generated workflow starts; every Ctrl-W in the generated workflow, including the one to reopen the dismissed finish board, was lost. The engine side (`review_completed_workflow` waits on its request channel after Dismiss) and the local TUI were correct. The relay now always takes the request sender (the event queue is already per command, as design.md requires) and scopes only the stuck receiver to a live launch window. Test: `command::relay::workflow_requests_reach_an_engine_attached_after_its_launch_window_closed` (leader attaches, exits; engine attaches; final step exits; Ctrl-W reaches the engine, not the leader). |
| 6 [BUG] Teardown `push_branch` failed with `conflicting container options: env(GIT_CONFIG_GLOBAL) refused` and `create_pull_request` was skipped (2-repo named project, builtin runtime, daemon backend, `--dynamic`) | Pre-existing on `main`, not a WI 0165 regression. `apply_grant_overlays` (`exec_workflow/prerequisites.rs`) put a grant's `env_literals` (`GIT_CONFIG_*`, `GIT_DIR`, `GIT_WORK_TREE`, `GH_REPO`, ...) into the step's `env()` map, which `PhaseStepContainerSpec::options` turns into name-passed `EnvOverride`s. WI 0057/0162 (`4a5f1539`) later added the `GIT_CONFIG_` prefix to the caller-env deny-list, so every credentialed phase step that resolves options (foreground, named-project background) has been refused since; the Docker/Apple single-repository background path skipped validation and instead set those values in the runtime CLI's own environment. Grant tests stopped at `GrantOverlays` or fed `env_literals` straight into a host shell, so no test resolved a credentialed step's container options. Grant settings now travel in a separate `PhaseEnvironment::literal_env` (`add_grant`/`add_grant_literals`, also used by `publication.rs`, which had the same mistake) and reach the container as `KEY=VALUE` literals through `PhaseStepContainerSpec::literal_env` and `BackgroundLaunchRequest::literal_env` (Docker/Apple argv, builtin background state). They win over an `env()` value, command secret or step `env` of the same name (a `GrantLiteralGuard` filters per-exec step `env`). Tokens and the fixed identity stay name-passed. The deny-list is unchanged. Tests: `engine::project::mounts::teardown_publication_grants_reach_phase_containers_as_literals` (real push/PR grants over a real isolated transport; foreground project options, named-project and single-repository background on fake Docker and Apple CLIs; literals in argv, token by name only, runtime CLI env untouched, step `env` cannot override, name-passed form still refused) and `exec_workflow::prepare::command_secrets_tests::push_grant_settings_are_container_literals_and_the_token_stays_name_passed`. |

Behaviour changes: library skills appear in the agent as `/<native>/<skill>`, not `/<native>/<library>/<skill>`. Two requested skills with the same name are refused. `skill(*)` no longer mounts the global directory as a whole: loose files and non-skill directories there are not delivered, and a skill linking outside the global directory refuses the launch. A plain `skill(name)` must contain a `SKILL.md`. A custom agent without `skills_dir` that is given a `skill()` overlay is refused. Credentialed setup/teardown steps work again on every runtime; their grant settings appear in container argv as `-e KEY=VALUE` (non-secret), are no longer output-redacted, and an `env()` or step `env` entry naming one of them is ignored for that step.

Tests: `tests/component/command/skill_overlays.rs` uses a fake `kpsh` library in the test's private data home and a recording runtime. It covers `exec prompt` for each of the eight builtin agents; `chat`, the launch a TUI tab dispatches; an `exec workflow` step's own `skill(kpsh)`; a custom agent with `skills_dir` and one without it (refused); `skill(kpsh/beta)` alone; and a library skill that links out of the library (refused). `engine::project::skills` covers the flat namespace and collisions for named projects, and per-skill `skill(*)` mounts. `docker::mount_order_tests` covers parent-first argv.
