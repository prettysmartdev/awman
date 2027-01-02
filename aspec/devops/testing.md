# Testing

The manifest test system is the only supported path. See [replacement-ledger.md](replacement-ledger.md) for coverage decisions and evidence. The release path and its residual risks are in [release.md](release.md).

How awman's tests are organised, isolated, selected and run. The contract itself
(suites, tiers, capabilities, gates, quarantine) lives in `ci/gates.toml`; this
document explains it and is checked against it by `cargo xtask gates check`.

<!-- gates:begin contract -->
Generated from `ci/gates.toml` (schema 2).

| Gate | Budget (minutes) | Required status |
| --- | --- | --- |
| main | 20 | gate |
| native-diagnostic | 120 | operator diagnostic |
| nightly | 60 | gate |
| nightly-artifacts | 90 | gate |
| nightly-kit | 10 | gate |
| pr | 10 | gate |
| release | 15 | gate |

| Tier | Per-test deadline (seconds) | Guarantees |
| --- | --- | --- |
| artifact | 300 | tempdir, loopback, subprocess, release-artifact |
| boundary | 120 | tempdir, loopback, subprocess, awman-binary, fake-cli, local-git |
| component | 60 | tempdir, loopback, subprocess, awman-binary, fake-cli, local-git |
| guest | 300 | tempdir, loopback, subprocess, awman-binary, hypervisor, builtin-payload, guest-fixtures |
| soak | suite-specific | tempdir, loopback, subprocess, awman-binary |
| unit | 1 | tempdir |

Unit, lint, doctest and parity suites always run. Unknown/shared paths select the full PR set. Main and merge-group run the full set. Required skips, missing evidence and expired quarantine fail the gate.
<!-- gates:end contract -->

## Tiers

A tier is defined by what a test is **guaranteed** to have and what it **may**
request. A test never discovers its environment and skips; it asks for a
capability and either gets it or the run is `blocked`.

| Tier | Binary / location | What it is for | Real engines, guests or network |
|---|---|---|---|
| `unit` | pure contract modules and doctests | pure functions and data; files in a private temp directory only | never: no sockets, no processes |
| `component` | `tests/component/` (package `awman-cli`, target `component`) | commands, engine, daemon, squad, worker and frontends against fakes; runs both the builtin and the daemon backend | never |
| `boundary` | `tests/boundary/` (target `boundary`) | the real Docker Engine, registry, Git transports, and Apple Containers, to prove the fakes tell the truth; also the built [default agent images](#default-agent-images) | only those named in `AWMAN_TEST_HOST_RESOURCES` |
| `guest` | `tests/guest/` (target `guest`, feature `guest-drivers`) | real builtin microVM guests: boot, exec, import, network, upgrade, builder, strategy, aw | hypervisor, verified payload, pinned fixtures |
| `artifact` | `tests/artifact/` (target `artifact`) | the exact signed release executables, run as a user would, with no access to library code | the executable under test |
| `soak` | `tests/boundary/soak/`, guest soak | hosted latency, fuzz and registry runs nightly; long guest runs only in the operator-run native diagnostic | as the suite declares |

`unit` and `component` are what `make test` runs. `boundary`, `guest` and
`artifact` need a named host resource or a release executable and run on the
matching CI platform (see [cicd.md](cicd.md)).

The scheduled coverage job prepares the hosted Linux Docker engine, loopback
registry and SSH transport, grants public-network and enforced-offline tests,
fetches the pinned artifact-tier guest fixtures and predecessor, and supplies a
digest-verified release-profile builtin executable built from that run's source.
It also prepares the same owned TLS/authenticated read-only registry as the
private-registry soak, merges its disposable credential/CA grants into the
coverage invocation, and always removes only its owned registry and credentials.
Coverage downloads every amd64 image archive from the latest successful main
image run with read-only Actions access. Each producer, platform and current
image input hash is checked before the archives are granted to the unchanged
agent-image contract. Missing archives or changed recipes fail setup; this
neither rebuilds nor publishes images. Producer and archive receipts are retained.
The job verifies the hosted Linux KVM device and its access before granting
hypervisor use to the selected artifact contracts. These grants do not provide
Apple Containers. The Linux predecessor fixture is the published v0.15.3
builtin executable, pinned by its checksum and verified release provenance.
The full workspace remains selected and unavailable native capabilities remain
nonpassing; hosted coverage cannot substitute for an approved release native host.
The coverage job and its owned runtime reservation allow 90 minutes for fixture
setup, instrumentation and the complete workload. The previous 45-minute job
limit interrupted the 4,997-test workload after 3,774 tests; individual test
deadlines, selected tests and failure verdicts remain unchanged.
Coverage uses cargo-llvm-cov's supported `LLVM_PROFILE_FILE_NAME` override with
LLVM's eight-slot per-binary merge pool. It retains all instrumented executions'
counters without creating a complete raw profile for each test/child PID.
The diagnostic log records generated coverage/input directory sizes as well as
filesystem space. A runner disk failure or incomplete inventory stays nonpassing.

Credential-monitor fixtures drop their leases, await `CredentialRefreshMonitor::shutdown`,
and only then retire private storage. A tick temporarily holds an `Arc`, so dropping
the fixture's handle alone does not prove that its worker or blocking authority
operations have finished. Shutdown completion is shared across waiters; it does not
add host-ping triggers or weaken credential, ownership or leak assertions.

Live daemon observers retain the database connection prepared before the observed
workload or restart. Polling a cleanup record must not reopen the store and run
schema migrations against an active writer. A persisted-state contract holds an
uncommitted writer while the retained reader checks the previous committed row,
then checks the new row after commit. Endpoint identity, session fencing, polling
deadlines and SQLite lock waits remain unchanged. Fixtures release their database
handles before retiring private state.

Real registry worlds sharing a granted loopback service use separate repository
namespaces and private cache state. Content-addressed blobs do not make mutable
tag updates safe to share: another world can overwrite the tag or expose a
partially written registry link. Proxy and transport-fault requests use the same
world-owned repository; retry limits, authentication and identity assertions stay
in force.

## Capabilities

The capability ids are defined in `ci/gates.toml` (`[capabilities.*]`) and
implemented as probes in `crates/awman-test-support/src/capability.rs`.

| Capability | Meaning | Real resource named by |
|---|---|---|
| `tempdir` | private temporary directory | always granted |
| `loopback` | private loopback TCP and Unix sockets | always granted |
| `subprocess` | owned, supervised child processes | always granted |
| `awman-binary` | the immutable debug `awman` built for this run | the build |
| `fake-cli` | an owned fake command-line executable | the build |
| `local-git` | Git in private repositories with a sanitised config | the host `git` |
| `docker` | a private Docker Engine | `docker=<DOCKER_HOST>` |
| `local-registry` | a loopback OCI registry | `local-registry=<ip:port>` |
| `git-transports` | loopback SSH and HTTP Git servers | `git-transports` |
| `apple-containers` | the Apple Containers service | `apple-containers` |
| `hypervisor` | Hypervisor.framework or KVM | `hypervisor` |
| `builtin-payload` | the verified builtin payload | `builtin-payload=<dir>` |
| `guest-fixtures` | pinned guest OCI and Docker-save archives | `AWMAN_TEST_FIXTURES` |
| `previous-release` | the pinned previous release executable | `AWMAN_TEST_FIXTURES` |
| `release-artifact` | a release executable with a known digest | `AWMAN_TEST_ARTIFACT` and `AWMAN_TEST_ARTIFACT_SHA256` |
| `offline` | enforced offline network | `offline` |
| `public-network` | public registry access | `public-network` |
| `registry-credentials` | private registry credentials | `registry-credentials=<file>` |
| `agent-images` | built default agent images, one OCI layout tar each | `agent-images=<absolute dir>` |

`agent-images` is provided by no platform, so no gate can place
`boundary-agent-images` and a `--tier boundary` run leaves it out. The job that
built the images names the suite with `--suite`; without the directory it is
`BLOCKED`, never a pass.

`previous-release` is required by published-predecessor upgrade suites, rather
than every guest test. The first Linux builtin release runs separate cached
executable-replacement and offline artifact suites. Once a reviewed Linux
predecessor pin exists, native validation additionally requires the published
upgrade suites; missing or invalid predecessor bytes then block the run.

`sandbox.require::<Capability>()` returns a `Granted<C>` or panics:

- `MISPLACED[<id>]`: the tier neither guarantees nor allows that capability. The
  test is in the wrong tier. Fix the test, never the manifest.
- `BLOCKED[<id>]: <reason>`: the capability is allowed but absent (no Docker
  daemon, no hypervisor, fixture not pinned). The run records the cell as
  `blocked`, which fails the gate. A capability is **never** a reason to skip.

A test whose capability disappears while it runs (Docker restarted, VM lost) is
classified `blocked`, not `failed` and not `passed`: on failure the support
crate re-probes the capabilities the test held and records losses in
`capabilities_lost`.

Real host resources are used only when named. `AWMAN_TEST_HOST_RESOURCES` is a
comma-separated list: `docker=unix:///var/run/docker.sock,git-transports`.
Unset means none, so a bare `cargo test` can never touch a real engine, boot a
guest or reach the network.

**Artifact-tier service grants.** The artifact tier allows `docker` and
`apple-containers` for exactly one suite each, `artifact-docker-smoke` and
`artifact-apple-smoke`; the manifest policy rejects either capability on any
other artifact suite. A release native kit grants only what its suite requires
(`docker` or `apple-containers`, no hypervisor or offline grant); the pinned
guest fixtures are validated kit inputs. See
[Required release checks](#required-release-checks).

**BLOCKED versus FAILED.** A missing capability, an unsupported host, an unavailable service or an unprovisioned input reports `BLOCKED[...]` and is never a pass. A wrong product behavior, a failed or skipped test, or a surviving owned object is FAILED. Evidence files never record a key.

## The support crate: `awman-test-support`

Every test in the `component`, `boundary`, `guest` and `artifact` tiers gets its
world from `crates/awman-test-support`. It does not depend on `awman`; tests
import both.

```rust
use awman_test_support::{TestSandbox, TestCase, Tier, OwnedCommand, OwnedChild, Ready, Exit, Stdin,
    EnvMap, Ports, Leak, wait_for, wait_for_with, wait_for_async};
use awman_test_support::capability::*;
use awman_test_support::fixtures::{RepoBuilder, ConfigTree, WorkItemBuilder, WorkflowBuilder,
    OciImageBuilder, CredentialFiles};
use awman_test_support::fakes::{FakeCli, FakeRegistry, FakeWorkServer, FakeGitHttp};
use awman_test_support::{conformance, golden::assert_golden, evidence};
```

### Sandbox

In a tier binary, always create the sandbox through that tier's glue so the right
executables and tier are registered:

```rust
let sandbox = support::sandbox("engine::git::clone_over_ssh");
```

(`support::soak_sandbox` exists in the boundary tier.) Directly, use
`TestSandbox::for_test(TestCase::component(id))` (also `boundary`, `guest`,
`artifact`, `soak`). `TestSandbox::new()` is **unit tier**: files only; calling
`command()`, `pty_command()` or `ports()` on it panics with `MISPLACED[…]`.

A sandbox owns a private directory tree: `root() home() xdg_config() xdg_data()
awman_home() tmp() bin() work() sock_dir()`. `env()` / `env_mut()` is the
**complete** child environment: `HOME`, `XDG_*`, `AWMAN_HOME=$HOME/.awman`,
`TMPDIR`, a `PATH` of `<sandbox>/bin` plus system directories,
`AWMAN_TEST_ISOLATION=1`, a Git config with no hooks, helpers, signing,
fsmonitor or automatic maintenance,
`GIT_TERMINAL_PROMPT=0`, `TZ=UTC` and `LC_ALL=C.UTF-8`. Nothing is inherited from
the developer's shell, so no real keychain, clipboard, daemon, home directory or
Git setup is ever reachable.

Other sandbox methods: `register_exe`, `allow_tool`, `install_exe`,
`install_fake`, `fixture(id)`, `note(key, value)`, `redact(secret)`,
`on_finish(name, check)`, `finish()` (also run on drop) and
`support::env_snapshot(&sandbox)` for the library's `EnvSnapshot`.

### Processes

`sandbox.command(program)` builds a supervised child: `.arg/.args/.env/.envs/
.env_remove/.current_dir/.stdin(Stdin::…)/.label/.deadline/.ready(Ready::…)/
.max_output`, then `.spawn()` (returns after the readiness condition) or `.run()`
(returns `Output { exit, stdout, stderr }`). The default deadline is the tier's
per-test budget. `Ready` is `Immediately`, `StdoutLine(prefix)`,
`StderrLine(prefix)`, `FileExists(path)`, `TcpAccepts(addr)` or
`UnixAccepts(path)`. `OwnedChild` offers `wait`, `interrupt`, `terminate`,
`kill_and_reap`, `wait_for_stdout` and friends; `sandbox.pty_command(p)` gives a
`PtyChild` for terminal-driven tests. On Unix, `PtyChild::wait(limit)` also
drains terminal output to EOF within that limit. Reading `output_so_far` after
wait includes the final transcript bytes; a descendant holding the terminal open
fails the wait instead of producing a truncated successful transcript. Windows
ConPTY execution is validated by the hosted Windows component gate.

Program names resolve through the sandbox `PATH` only. These are refused with a
`REFUSED:` panic: agent executables (`claude`, `codex`, `gemini`, `opencode`, …,
also as interpreter arguments), keychain, clipboard and privilege tools
(`security`, `secret-tool`, `pbcopy`, `xclip`, `wl-copy`, `sudo`, …), executables
inside the sandbox that were not installed with `install_fake`/`install_exe`, and
anything outside the system tool directories that was not registered. A fake
installed under an agent's name is allowed: agents are only ever *faked* in
tests, never run on the host.

Windows job membership queries retain the 4,096-ID bound. Incomplete counts
that fit the allocated buffer get at most 250 ms to settle; only a complete
snapshot reaches the retained-handle liveness and PID-reuse checks. Persistent
inconsistency or query failure stays unverifiable and fails the leak check.

At the end of a test every owned process, port, socket and directory is checked.
A survivor, an address still accepting connections, or a socket file left in
`sock_dir` is reported as a `LEAK` and fails the test.
On Linux, when procfs is available, TCP ownership includes the original socket
inode: an unrelated test reusing a closed address is not a surviving resource.
Without that identity evidence the checker conservatively probes the address.

Release database handles and other file owners before calling `finish()`. For
ordinary scoped tests, declare the sandbox first and let its checked `Drop` run
after the remaining locals; Unix allowing an open file to be unlinked is not
proof that the same cleanup is correct on Windows.

Compile platform-specific component contracts only on the platforms they test
with `#[cfg(...)]`. Keep their applicable platforms covered by the manifest;
an ignored test in a selected suite cannot satisfy the gate. Split independent
protocol or release scenarios into separately scheduled cases when their combined
runtime exceeds the tier deadline. Preserve the assertions and deadline.

### Ports, waiting and time

- `sandbox.ports().tcp_listener()` binds `127.0.0.1:0`; `.unix_socket(name)`
  returns a path in a short socket directory (at most 103 bytes, the macOS
  limit); `.track(addr)` registers an address a child reported.
- `wait_for(what, limit, || Option<T>)`, `wait_for_with(…, diagnostics)` and
  `wait_for_async(what, limit, || async { Option<T> })` poll a condition with a
  deadline. Prefer `Ready`, `wait_for_stdout` and
  `FakeCli::wait_until_held/wait_for_calls`.
- No other sleeping. direct `sleep` calls in test code are rejected by H3.

A fixture that directly arranges an already-running worker command waits for
`PullHandle::initial_recovery_complete` first. Bootstrap starts the worker pool
asynchronously; its initial recovery correctly treats an unowned running row as
interrupted. Waiting for that observed recovery boundary belongs to setup, before
starting any lease or teardown measurement. It does not extend those assertions.

Countdown contracts arrange a board request already queued at countdown entry
to cover a request arriving after the outer select polled an empty channel.
For setup/teardown, both silence and reported-status countdowns must keep
ticking until a live control arrives; ordinary steps must retain their queued
board request. The existing complete remediation/retry journey and timing
assertions remain selected alongside this deterministic boundary regression.

### Fakes and conformance

- `FakeCli`: `fake.on(&["image","inspect"]).stdout(..).stderr(..).exit(n)
  .hold_until_released().touch(path).read_stdin().spawn_child();` The longest
  argument match wins, later rules win ties. Add `.ending_with(&[...])` to
  match a command suffix after variable flags or generated container names;
  both the prefix and suffix must match. `.console_vt()` makes a fake terminal
  client enable Windows console VT output, as a real terminal-aware CLI does;
  pipes and Unix terminals are unchanged. `calls()` returns every invocation
  (`argv`, `env`, `cwd`, `stdin`, `exit`), plus `wait_for_calls`,
  `wait_until_held` and `release`. `fakes::docker_cli_baseline(&fake)` installs
  rules that satisfy `conformance::docker_cli`.
- `FakeRegistry::start(&sandbox)`, `FakeGitHttp::start(&sandbox, &dir)` and
  `FakeWorkServer::start(&sandbox).await`. **Await `FakeWorkServer::shutdown()`
  before the test ends**, or its port is reported as a leak.
- `conformance::{docker_cli, registry, work_server}` run the same contract against
  a fake in the `component` tier and against the real service in the `boundary`
  tier, and `ConformanceReport::assert_conforms()` fails on any difference. A fake
  with no conformance check behind it is not trusted.

### Fixtures

- `RepoBuilder::new(&sandbox, "name").file(path, content).branch("main").init()`
  makes a Git repository with a fixed author and dates, so commit SHAs are
  identical on every run. The returned `Repo` has `git(&[..])`, `write`,
  `commit`, `head`, `create_branch`, `checkout`, `worktree`, `bare_remote`, `push`.
  Implicit maintenance and background auto-GC are disabled in the sandbox's
  Git config. A test that exercises maintenance must opt in and supervise it;
  the process leak check still rejects live descendants after a command exits.
- `ConfigTree::new().global(json).repo(json).write(&sandbox, Some(repo))`.
- `WorkItemBuilder`, `WorkflowBuilder`, `OciImageBuilder` (layers → manifest,
  config, index; `write_layout`, `write_archive`) and `CredentialFiles` (fake
  Claude, Codex and `gh` credential files whose secrets are `test-secret-…` and
  are redacted from failure output).
- `ReadOnlyDir::new(&dir)` (Unix) makes a directory refuse new, renamed and
  removed entries until the guard is dropped, for root as well: mode bits for
  an ordinary user, the immutable flag where those do not bind. Use it instead
  of `chmod` for a test about a write or delete that is refused; where the
  refusal cannot be had it is `BLOCKED[read-only-dir]`.
- `sandbox.fixture(id)` returns a file from the content-addressed fixture store,
  verified against `[fixtures.<id>]` `sha256` in `ci/gates.toml`. A fixture whose
  pin is still `pending` produces `BLOCKED[fixture:<id>]`.
- **aw journeys.** `boundary-aw-docker`, `boundary-aw-apple` and `guest-aw` run
  the same steps (`tests/boundary/support/aw_journey.rs`) through the real
  `awman`: one-shot, interactive, reviewed workspace setup, resume in a new
  container, a fork that is made, kept and run again with `-m`, a widening manifest edit
  refused in a headless run (`AW0230`), and a widening change on disk asked about in
  a terminal chat. The image is the shipped `templates/Dockerfile.aw` plus one layer
  that starts a scripted model (`tests/fixtures/aw/journey/`) on loopback beside
  the unmodified aw, so no key, provider or network is used at run time. The
  template's reviewed digests are the only source of aw's identity; while any is
  missing the suites report `BLOCKED[aw-release-pins]`. The microVM suite takes
  its image from the host's container store, so it needs Docker (Linux) or Apple
  Containers (macOS) as well as a hypervisor.

### Evidence and goldens

A failing or blocked test with a sandbox writes `records/<id>.json` to
`$AWMAN_TEST_EVIDENCE_DIR/records/`, or to `<sandbox>/evidence/records/` with the
sandbox kept and its path printed. The record holds the test id, tier, seed,
target, toolchain, fixtures, processes with their output files, capabilities
held and lost, leaks, the panic message with its location and a `reproduce`
command. Call `evidence::note("seed", …)` or `sandbox.note("vm", …)` to add
facts a reader will need.

`assert_golden(path, actual)` compares against a checked-in file. It rewrites
the file only when `INSTA_UPDATE=always` is set and never when `CI` is set.

### Process variables

Test code reads the environment only through `awman_test_support::runtime_env`
(`AWMAN_TEST_TIER`, `AWMAN_TEST_FIXTURES`, `AWMAN_TEST_ARTIFACT`,
`AWMAN_TEST_ARTIFACT_SHA256`, `AWMAN_TEST_RUN_CONFIG`, `AWMAN_TEST_TMPROOT`,
`AWMAN_TEST_EVIDENCE_DIR`, `AWMAN_TEST_HOST_RESOURCES`, plus `INSTA_UPDATE` and
`CI`). These are the `[test_env]` table in `ci/gates.toml`. The only other
`AWMAN_TEST_*` names allowed anywhere are the `[[shipped_switch]]` entries
(`AWMAN_TEST_ISOLATION`, `AWMAN_TEST_DOCKER`, `AWMAN_TEST_APPLE_CONTAINER`, `AWMAN_TEST_BUILTIN`), which exist in the shipped binary,
can only *reduce* what awman may do, and are each proven by a test in the
artifact tier. `AWMAN_TEST_DOCKER` and friends are no longer test-selection
switches: whether a test runs is decided by the tier and the capability it
requires.

## Fixture rules

1. **Everything a test touches is created inside its sandbox.** No test reads or
   writes the real `HOME`, `XDG_*`, `AWMAN_HOME`, keychain, clipboard, Git
   config, launchd or `systemd --user`.
2. **No process-global state.** No `env::set_var`/`remove_var` and no
   `set_current_dir` (hygiene H1); pass an environment (`EnvSnapshot`,
   `env_mut`) or a directory explicitly. That is what allows tests to run in
   parallel, and nextest runs each test in its own process on top of it.
3. **Processes and ports are owned.** Spawn through `TestSandbox::command` (H2),
   bind through `Ports` (H4); no fixed ports. Nothing outlives the test.
4. **No sleeping, no polling by hand.** Use `Ready` and `wait_for` (H3).
5. **No agent runs on the host.** Agents are fakes, or run in a real container or
   guest in the boundary and guest tiers (H10).
6. **Time is injected.** `ManualClock` and paused Tokio time are for the unit
   tier only (H8).
7. **Determinism.** Fixed Git identities and dates; seeds recorded with
   `evidence::note`; `TZ=UTC`, `LC_ALL=C.UTF-8`.
8. **Fixtures are pinned.** External inputs (guest OCI archive, payloads,
   previous release) are addressed by SHA-256 in `ci/gates.toml` and fetched with
   `cargo xtask fixtures fetch`. There is no unpinned fallback.
9. **Real resources are named by the caller**, never assumed
   (`AWMAN_TEST_HOST_RESOURCES`).

`cargo xtask lint hygiene` checks direct Rust resource calls (H1–H4, H7, H9 and H10) and structural assertion control flow (H5). The support crate implements the reviewed low-level primitives. H6/H8 tier placement, fixed-port intent and macro/alias indirection also require code review; syntax checks are not a proof of isolation or semantic coverage. The manifest capability boundary enforces resource grants at execution time.

| Rule | Forbids |
|---|---|
| H1 | `env::set_var`, `env::remove_var`, `set_current_dir` in test code |
| H2 | `Command::new` in test code outside `awman-test-support` |
| H3 | `sleep` in test code |
| H4 | fixed ports and unowned listeners |
| H5 | tests that can pass without asserting: early return before the first assertion, return after a skip message, assertions only under an `if`/`if let Ok/Some` with no failing alternative, an error discarded with `.ok()`, `#[ignore]` without a `not-applicable:` reason |
| H6 | sockets, processes, `TestSandbox::command` or `require::<…>` in tests assigned to the unit tier |
| H7 | reading the environment in test code outside `runtime_env`; unreviewed `AWMAN_TEST_*` names |
| H8 | `ManualClock` outside test code; paused Tokio time outside the unit tier |
| H9 | `use awman` in `tests/artifact/`; new users of `tests/helpers` or the `test-support` feature |
| H10 | passing an agent command directly to `TestSandbox::command` |

A reviewed direct-resource exception is a function doc comment:
`/// hygiene-allow(H<n>): <concrete ownership or inspection reason>`.
This is used for the runner sweep fault injection and the leased Unix listener double. Build metadata (`CARGO_MANIFEST_DIR`) may be read to locate committed tools. Do not suppress a real ownership defect.

## Naming

A test's id is `<package>::<target> <module path>::<test name>`, for example
`awman-cli::component engine::git::clone_over_ssh`. Suites select tests by the
**first module segment**, so the file's location decides which suite runs it:

| Where | First segment | Suite |
|---|---|---|
| `tests/component/data/` | `data::` | `component-data` |
| `tests/component/engine/` | `engine::` | `component-engine` |
| `tests/component/command/` | `command::`, `command::builtin::`, `command::daemon::`, `command::differential::` | `component-command*` |
| `tests/component/frontend/`, `daemon/`, `squad/`, `worker/`, `security/`, `tools/` | the directory name | `component-<name>` |
| `tests/component/parity/` | `parity::builtin::`, `parity::daemon::`, `parity::differential::` | `component-parity-*` |
| `tests/boundary/docker/`, `registry/`, `git/`, `apple/`, `conformance/`, `templates/`, `aw/`, `agent_images/`, `soak/` | the directory name | `boundary-*`, `soak-*` |
| `tests/guest/boot/`, `exec/`, `import/`, `network/`, `upgrade/`, `builder/`, `strategy/`, `aw/`, `soak/` | the directory name | `guest-*` |
| `tests/artifact/entrypoints/`, `deps_scan/`, `signed_boot/`, `apple_smoke/`, `docker_smoke/`, `upgrade_policy/`, `smoke/`, `switches/`, `measure/` | the directory name | `artifact-*` |
| inline `#[cfg(test)]` in a crate | the crate's module path | `unit-<crate>` |

A feature that spans domains keeps one sub-module per domain rather than a new
top-level module or suite: project tests (WI 0045) live in
`tests/component/<domain>/project/` (`data::project::`, `command::project::`,
`engine::project::`, `daemon::project::`, `security::project::`) and are selected
by their domain's existing suite. Real-runtime project acceptance (several
repository mounts plus the `/awman/project` setup mount, and the explicit refusal
on a runtime without that capability) belongs to the existing `boundary` and
`guest` directories and requests the matching capability; it adds no tier.

The Squad task editor (WI 0150) follows the same rule. Pure candidate,
revision and diff tests are inline and listed in `unit-awman`; task-store
journal and recovery tests are inline in `component-core-internals`; gateway
journeys are `squad::task_editor::` (`component-squad`); the command loop is
`command::` and `command::daemon::` (`component-command`,
`component-command-daemon`); the dispatched TUI journey and its real-terminal
smoke are `frontend::` (`component-frontend`). A save interrupted between the
task file and the row is tested by fault injection in the store and by
starting the daemon over a leftover journal entry, never by timing.

Project workflow regression registration:

| Contract | Existing suite / selection |
|---|---|
| Scoped discovery, frozen input and same-number identity | `component-command`: `command::project::setup::work_items::` |
| Mount subsets, phase cwd, persisted entry binding sets, resume admission and staged-input journeys | `component-command`: `command::project::workflow::{mount_subsets,integration}::` |
| Prompt-only queued admission refuses workflow reinterpretation | `component-command`: `command::project::admission::a_sealed_prompt_job_cannot_be_reinterpreted_as_a_queued_workflow` |
| Private resume inputs stay out of status mirrors, events and HTTP responses | `component-daemon`: `daemon::workflow_context::status_mirrors_events_and_http_omit_private_resume_inputs` |
| Worktree ownership, per-binding teardown and repository summaries | `component-command`: `command::project::worktrees::`, `command::project::publication::` |
| Remediation scope and engine state | `component-core-internals`; engine publication also uses `component-engine` |
| Persisted projects, session reconciliation, mutation leases and approval authority baselines | `component-core-internals`: `data::project::store_contracts::` |
| Real subset mounts and absent Git metadata | `boundary-docker`; the shared project proof also runs in `boundary-apple` and `guest-exec` |

All children are included by the existing recursive domain path globs and
module filters in `ci/gates.toml`. No additional suite or tier is introduced.
Docker, Apple Containers, a hypervisor and pinned guest fixtures remain typed
capabilities: missing infrastructure is **BLOCKED**, never a passing skip.

Test function names describe the behaviour and its outcome
(`sandbox_refusal_precedes_task_allocation_and_every_runtime_call`), not the
function under test. A test that must pass for a release is registered by id in a
`[[release_critical]]` row of `ci/gates.toml`; renaming it without updating the
row fails `cargo xtask gates check`.

## How to add a test

**Revised after adversarial review (WI 0045 acceptance).** Project coverage must include racing
setup symlinks/reparse points, hardlinks, protected auxiliary Git mounts, alternate writable aliases,
approval laundering, unauthorized UUID-based context access, direct metadata overrides, mounted-repo
policy intersection, immutable image/config/definition retry and queue behavior, forged agent-visible
state, same-workflow concurrent runs, changed source identities, per-step cwd/agent prompt agreement,
named-project planning writes, all-binding session isolation, secondary teardown publishing, native
same-cwd instance isolation, lifecycle-lease deletion and post-create
audit cancellation. Exercise complete foreground/background phase mounts on Docker, Apple and builtin;
assert WSP refusal before allocation. Use existing domain suites and registered boundary/guest
capabilities. Missing infrastructure is blocked evidence. Design review alone does not claim runtime
test success; implementation runs the applicable manifest gates and architecture checks.

1. **Pick the lowest tier that can prove it.** Pure logic → inline unit test next
   to the code. A command, engine or frontend behaviour against fakes →
   `component`. A claim about a real engine or service → `boundary` (and a
   conformance check if you are adding a fake). A real guest → `guest`. A claim
   about the shipped executable → `artifact`.
2. **Put it where the suite filter finds it** (table above) in an existing module,
   or add a module and declare it in that tier's `main.rs`. A test file that is
   not reachable from a Cargo target is reported by `gates check` as an
   unregistered test file.
3. **Build the world from the sandbox.** `let sandbox = support::sandbox("<module
   path>::<test name>");`, fixtures from `RepoBuilder`/`ConfigTree`, fakes from
   `FakeCli` and friends, and `sandbox.require::<…>()` for anything real.
4. **Assert something that can fail.** Do not return early, do not wrap
   assertions in `if let`, do not swallow errors. Missing prerequisites are the
   sandbox's job: they panic `BLOCKED[…]`.
5. **Run it.**
   - `cargo nextest run -p awman-cli --test component -E 'test(=engine::git::my_test)'`, or
   - `cargo xtask test run --suite component-engine`.
6. **Run the lints.** `make check` (lints plus the unit tier of the crates you
   changed) then `make test`. If you added a new suite, tier, capability, test
   file location or fixture, edit `ci/gates.toml`, run `cargo xtask gates render`
   and `cargo xtask gates check`; the workflows, `.config/nextest.toml` and the
   documentation blocks are generated from it.
7. **Golden files.** `cargo xtask test update-golden --suite <suite>` reruns the
   suite with `INSTA_UPDATE=always` and rewrites them (`assert_golden` refuses to
   rewrite when `CI` is set); review the diff like source. The command
   reference is one: `make docs-reference` regenerates
   `docs/14-command-reference.md`.

### Where recovery and leases are tested

| What | Where |
|---|---|
| What becomes of each kind of interrupted command, and the hold on its session | `daemon::restart_recovery` |
| Owner leases: routes, epochs, expiry, takeover, and the work that a lease ends | `daemon::session_leases` |
| Snapshots, also at scale, with other methods and under a lease | `daemon::session_snapshots::*` |
| `agents` on session create | `daemon::session_agents` |
| The settings profile of a lost run: proof, waiting, refusal, held containers | `command::settings_profiles::recovery` |
| A real daemon process killed at each point of a command, counting launches | `daemon::kill_points` |
| The same promises against a real Docker Engine: a container that ignores SIGTERM or was never started, and the address of `host.awman.internal` | `docker::recovery`, `docker::host_access` (boundary) |

A test that says "after a crash" either kills a real process or writes the exact
state that a kill leaves. A clean shutdown is not a crash.

Property tests use `proptest` and snapshot tests use `insta` (pinned in
[localdev.md](localdev.md)). Record the seed of a property test with
`evidence::note("seed", …)` so a failure is reproducible.

## Reproducing a CI failure

Every failed or blocked cell uploads a `failure-<job>-m<index>` artifact. The
`gate` job's summary links each one and prints the cell's `reproduce` line.

1. Download the artifact: `gh run download <run id> -n failure-<job>-m<index>`.
2. Open `records/<id>.json`. It names the test, tier, platform, toolchain, seed,
   fixtures and capabilities, lists each process with its stdout and stderr files
   (copied next to the record), and gives a `reproduce` command, normally:
   `cargo nextest run -p awman-cli --test component -E 'test(=engine::git::clone_over_ssh)'`.
3. Check out the commit named in the run, with the toolchain in `rust-toolchain.toml`.
4. Install the pinned runner once: `cargo xtask test install-runner`.
5. Run the `reproduce` command. For a `boundary`, `guest` or `artifact` test also
   provide what the record's `capabilities` lists: `AWMAN_TEST_HOST_RESOURCES`
   for boundary, `cargo xtask fixtures fetch --tier guest` and a hypervisor for
   guest, `AWMAN_TEST_ARTIFACT` (plus `AWMAN_TEST_ARTIFACT_SHA256`) for artifact.
6. For a flaky test, replay the shuffle seed from the record: `cargo xtask test
   run --suite <suite> --shuffle-seed <N>`.
7. `BLOCKED[…]` means the environment, not the product: fix the runner or the
   missing pin and rerun the job. `LEAK:` lines name the process, port or socket
   the test left behind.

A whole cell can be replayed from a CI build with `cargo xtask test run --archive
<file> --shard <i/N>` against the downloaded `test-archive-<build>` artifact.

## Quarantine and overrides

A flaky or temporarily broken test is quarantined in `ci/gates.toml` with a
reviewed entry:

```toml
[[quarantine]]
test = "awman-cli::component engine::git::example"
owner = "@handle"
issue = "https://github.com/<owner>/<repo>/issues/NNN"
expires = "2026-12-31"
```

- A quarantined test still runs and its result is still recorded; quarantine does
  not hide it from the evidence.
- Every entry needs an owner, an issue and an expiry date. An expired entry fails
  planning, aggregation and promotion; it is never extended silently.
- Quarantine cannot make a **required** case green: release-critical scenarios
  (guest boot, upgrade from the previous release, strategy matrix, signed offline
  session), artifact integrity and required hardware cells stay non-green while
  quarantined, and have no override path.
- An `[[override]]` (gate, cell, reason, expiry, approver) is the only way to
  accept a non-green cell, is limited to cells not marked non-overridable, and
  expires like a quarantine. Evidence expiry for a release is the earliest of its
  parts and of any quarantine or override deadline.
- `#[ignore]` is not quarantine. The only permitted form is
  `#[ignore = "not-applicable: <reason>"]` for a case that cannot apply on a
  platform, and the manifest must agree. Any other ignore is an "unexplained
  skip" and fails the gate.
- The nightly flake hunt reruns every tier five times with recorded shuffle seeds
  and opens a `flaky-test` issue with the failure record for any intermittent
  failure. Fix or quarantine within the issue's deadline; retries are zero for
  tests.

## Acceptance matrix

`ci/acceptance-matrix.toml` records important behavior anchors with named tests and gates. Platform, feature, runtime and complete suite selection come from `ci/gates.toml`; do not duplicate that Cartesian product by hand or demand one test per catalogue permutation. `cargo xtask matrix check` rejects missing behavior slices and nonexistent named tests. `covered` means executable coverage exists, not that it passed on a platform. Only actual run evidence establishes execution. Native evidence comes from the release command's checks on real hosts or the native diagnostic.

The manifest runner accepts `--test-threads N` (a positive integer) to limit
nextest parallelism without changing suite deadlines, retries or selection.

An archive-backed manifest run extracts its exact archive once into fresh private
run-owned state. Every suite's expected listing and execution use that payload's
Cargo and binary metadata, with the workspace remapped to the checked-out source.
They retain separate selections and fresh JUnit evidence. Missing payload metadata
fails the run; it never builds the checkout or reuses another invocation's payload.

Nightly mutation selects the UTC day from the immutable workflow invocation's
creation timestamp, retains that timestamp and freezes the existing 1/40 sample
once. A queued worker crossing midnight cannot change the selection. It is bound to
the source, tree, run and attempt. It divides that same sample among 128 hosted
partitions: residue `d + 40*p` modulo `40*128` is partition `p` of daily residue
`d` modulo 40. The union is unchanged, with no duplicate mutants. Each partition
keeps both workers, one compiler per worker, the complete original test selection
and all deadlines. Retained outcomes showed 471 seconds for baseline compilation
and 341 seconds to rebuild one mutant; the single job completed only 16 of 638
selected mutants before its one-hour limit. Parallel partitions address that
serial workload without treating a longer timeout as coverage.

A later 64-partition run demonstrated the remaining compile tail: one ten-mutant
partition completed eight before its unchanged one-hour job limit, with a
713-second baseline build and 508–752-second completed rebuilds. Its six surviving
mutants and two unfinished compiles remain findings. The 128 smaller partitions
reduce the work in each job while keeping both workers, one compiler per worker,
the entire original test inventory, all mutants and all deadlines. Only complete
source-specific outcomes establish that this schedule finishes.

Every partition retains its expected inventory and complete cargo-mutants output.
Reconciliation requires all 128 partitions, one successful build/test baseline in
each, and exactly one completed outcome for every selected mutant. Missing,
duplicate, unexpected, timed-out or partial results remain nonpassing. Surviving
mutants remain diagnostic findings, listed in summaries and retained in full;
completion does not establish that the surviving behavior is tested. This keeps
the existing Nightly verdict policy for diagnostics unchanged.

## Execution and evidence

Every selected suite must contain tests. The runner captures compiled inventory, executes with zero retries, clears stale JUnit, and records source hashes and actual results. Missing tests, required skips and changed inputs fail validation. Component contracts in private library modules are selected explicitly by the manifest; placement alone never grants unit-tier privileges.

Tests own their private HOME, Git configuration, processes and sockets through TestSandbox. The runner watches the real Git configuration for changes and checks for run-owned process leaks on Linux. It does not watch the operator's live `.awman` tree: an ordinary session may update its heartbeat or disk while tests run. Child environment and capability checks remain the test escape boundary. An unexpected write to the operator's `.awman` by a test child is no longer caught by the runner's filesystem canary; restore that detection only with ownership attribution, not a snapshot of unrelated user activity. This is test resource ownership, not a sandbox for hostile native code; never run an untrusted PR on a privileged host.

Windows build inputs include `LIB`, `INCLUDE`, `ProgramFiles`,
`ProgramFiles(x86)` and `ProgramData`: the pinned Rust compiler needs the
machine-wide installer location and configuration roots to discover MSVC.
The installer's COM server reads its installation metadata under `ProgramData`;
retaining only the executable location does not make that enumeration work.
This does not inherit user-profile paths, credentials or daemon addresses.
The tiny archive-reuse fixture locates the pinned compiler's bundled
`rust-lld.exe` through `rustc --print target-libdir` and requires the file to
exist before selecting it for that fixture. Rust's MSVC LLD flavor retains
SDK library discovery while avoiding MSVC's background telemetry helper.
Project and shipping builds retain their configured linker. Descendant,
private-directory, reparse, hard-link and cleanup checks remain strict; an
unexpected helper or cleanup error still fails the fixture.
A runner fixture inside a test owns its own private HOME and default roots;
it does not claim the outer
runner's already nested `AWMAN_TEST_TMPROOT`. Real explicit-root validation and
socket-path limits remain strict.

The real Docker host-access boundary arranges address availability within the
same 20-second readiness budget as its component fixture. Only the short probe's
timeout is transient; other errors and an unsupported host still fail. The
800-millisecond Docker queries and one-second status request remain bounded.
Container creation, name/address identity, negative host-access and actual
traffic assertions each keep their original single execution and limits.

On macOS every runner invocation defaults to a short, owner-only root under
`/private/tmp`, including hosted artifact tests. The ambient `/var/folders/...`
temporary directory is too long for the socket-path contract. On other Unix the
ambient temporary directory is used only while it fits the socket budget,
otherwise `/tmp`. An explicit `AWMAN_TEST_TMPROOT` must be absolute, an existing
writable directory and short enough (103 bytes on macOS, 107 elsewhere, counted as
the longest guest socket path under it); an invalid one is never replaced and the
run stops `BLOCKED[tempdir]: AWMAN_TEST_TMPROOT=<path> is <reason>`. All short
roots come from one 0700 allocator, shared with the release controller's native
staging. The existing `artifact-smoke` suite carries a regression that the guest
sockets fit whatever the ambient `TMPDIR` is, and the release workflow applies a
deliberately overlong `TMPDIR` on macOS immediately before the exact-asset smoke
entrypoint, without setting `AWMAN_TEST_TMPROOT`.

`--shuffle-seed` changes suite invocation order. It does not randomize tests inside a nextest invocation. Record repeats, time and failures accurately; a single clean run is not p95 or a long-term flake-rate measurement.

The Actions controller authenticates service run, attempt, job roles and artifact digests, downloads evidence independently, and compares selected compiled tests with passing JUnit. Native results and diagnostic evidence directories are operator evidence and cannot authorize CI publication. The release checks below are separate from the hosted gates.

## Native validation

Required release checks and broad native diagnostics have different purposes.

### Required release checks

`make release` runs exactly four native checks on the attested release bytes, on
operator machines: two on the release Mac and two on one Linux x86_64 host
(`LINUX_HOST` or the saved Git value; the source of that value never selects an
additional check). Attempts retained from earlier releases are read-only history
and keep the requirements they were created with; see [release.md](release.md).
The native checks use a prebuilt,
digest-bound kit produced by the hosted `release.yml` build (a standalone
`xtask`, the pinned nextest, the compiled artifact test target and its fake
companion, and a compiled inventory):

| Check | Suite | Host and asset | Grants, fixture |
|---|---|---|---|
| `native.macos-arm64` | `artifact-signed-boot` | release Mac, `awman-macos-arm64`: signed offline boot and persisted-state upgrade | `hypervisor`, `offline`; `guest-oci-base` and the previous release |
| `native.macos-arm64-apple` | `artifact-apple-smoke` | release Mac, `awman-macos-arm64` | `apple-containers`; `guest-oci-base` |
| `native.linux-x64` | `artifact-linux-boot` | Linux x86_64 over SSH, `awman-linux-amd64`: offline KVM boot | `hypervisor`, `offline`; `guest-oci-base-amd64` |
| `native.linux-x64-docker` | `artifact-docker-smoke` | Linux x86_64 over SSH, `awman-linux-amd64` | `docker`; `guest-oci-base-amd64` |

`artifact-apple-smoke` and `artifact-docker-smoke` each hold one release-critical,
non-overridable test,
`exact_asset_runs_a_synthetic_session_in_an_owned_container` (module
`apple_smoke` on macOS arm64, `docker_smoke` on Linux), with a 420-second suite
budget inside a 480-second kit budget. They appear in no gate cell. The test loads the pinned guest fixture locally under a reserved
tag (no registry pull), runs `awman ready --prepare-only --json` and one
synthetic `exec prompt` session through the exact asset in private state,
requires the guest output and exit 37, audits the running container's mounts and
removes and verifies its objects. The kit reserves those names before the run,
reconciles them independently afterwards (`cargo xtask test kit-reconcile`), and
voids a result that leaked an object or cannot verify absence. Without its
capability the test reports `BLOCKED[...]`, never a pass or skip.

Nothing is compiled, signed or rebuilt on the native hosts, and the host has no
Cargo or checkout. The runner verifies the kit's digests, runs with private
HOME and Git configuration, deadlines and an exact expected inventory, enforces
offline operation for the two boot checks (seccomp on Linux, the macOS sandbox
on the Mac), and writes `result.json`, JUnit and a runner log. The release
command accepts a result only when the raw inventory, JUnit, log, command exit,
environment contract, fixture and predecessor pins, source, tree, asset and kit
digests all reconcile with the attested kit; the Apple and Docker results also
need their bound service identity and ownership, session and cleanup documents.

A missing, short, skipped, blocked or failed result of any selected check
prevents sealing; there is no waiver. A pending fixture pin, missing capability,
unavailable service or signed-out CLI is `BLOCKED`, never a pass. Results are
operator evidence, not Actions attestations. See [release.md](release.md).

Test coverage of the release logic itself is hermetic. Suite `unit-xtask` covers
manifest policy, kit capability and cleanup handling, result verification, the native checks (with fake `ssh`, `docker` and `awman`
executables), the retained-attempt and legacy-ledger readers, the Linux admission, `release.sh` and `linux.sh` stdin and
interruption boundaries, bounded `gh` transfers, upload and publication
reconciliation, and timing completeness. The fake-SSH tests that execute the
Linux payload are Linux-only: on macOS and Windows they are absent from the
suite, not passing. Suite `xtask-pipeline` runs the fault-world scenarios of
`make release-rehearse` and requires its list to equal the compiled registry;
they include failed, private, unrecorded and partly tagged agent images. The
image phases, including the dry run of the tagging job, are covered in
`unit-xtask`.
The image build-lease and credential-deduplication races are product contracts in
`component-core-internals` and `component-data`; the focused release gate does
not run them. None of this is evidence that a real Apple Containers service,
Docker Engine or GitHub upload works; only a run against the real
services is.

On macOS the runner allocates a short private root under `/private/tmp` and
checks the canonical guest socket path against the 103-byte limit before
starting guest tests; a long ambient `TMPDIR` does not change this.

**Release admission, repair and staging contracts.** These are covered at the
lowest useful tier, with no new suite or gate:

- `unit-xtask` (component tier despite its historical name) holds the internal
  boundaries: exercises and cleanup through production process ownership and
  fake `ssh`/CLI programs (including the Docker endpoint-normalisation payload
  with conflicting ambient context and API variables, a lost response with
  independent cleanup, and kill and reap on timeout or interrupt), the
  safe-repair protocol (zero stop calls for a busy, unknown, unrelated, changed
  or uncoordinated builder; exactly one restart otherwise), the readiness cache
  (key, expiry, skew, corruption, never evidence), blob staging (one upload per
  shared digest, quarantine of a corrupt entry, a cancelled or lost upload),
  predecessor and temp-root validation, and collection clock skew.
- `xtask-release-contract` and `xtask-pipeline` hold the external contracts: the
  doctor modes and usage errors, `release-decide` and decision recovery, exact
  recovery commands, source-admission ordering, Ctrl-C acknowledgement and owned
  drain with completed work kept on resume, and the fault-world scenarios
  (including `native-staging-collects-other-results` and
  `runner-unacquired-retry-exhausted`), whose list must equal the compiled
  registry.
- `component-data` loads the actual builtin, Docker and Apple fixture
  configuration documents through the production resolver (with a negative
  control) from the one fixture builder in `tests/artifact/support`. The release
  controller's admission does not compile this regression: measured Cargo cost
  (192 s, then 338 s contended) exceeded the 30-second admission threshold, so
  admission reports `source.fixture-configs: NOT EXERCISED`, doctor
  `EXERCISE=1` can run it, and it remains required in the local, `pr` and `main`
  gates and in every hosted exact-asset fixture entrypoint. The migration ledger
  records the move and its residual risk.

None of these proves a real Apple Containers service, SSH
throughput, `strip` output or kit size. Those and the Linux predecessor pin and cache on the selected account
are **BLOCKED** evidence until run on the selected hosts, and fault-world
durations (modelled virtual time and driver overhead) are never publication
timing.

### Default agent images

Each image is checked at three points; none starts an agent session or holds a
credential.

1. **While it is built** (`cargo xtask images build`): `verify.sh` runs inside the
   image, first without network: user, home and working folder, no `sudo` and no
   password, only the expected setuid files, every tool of the base, the agent's
   version and the licence notices. Then, with network, `npm`, `pip`, `uv` and
   `rustup` install without root.
2. **From the host, on the exported bytes** (`xtask/src/images/inspect.rs`), since a
   program in the image could answer `verify.sh` as it likes: user, folder,
   entrypoint, labels, size, and in every layer unexpected setuid files, file
   capabilities, `sudo` or `doas`, accounts with uid 0 or a password,
   credentials, and proxy, mirror or CA settings of the build machine. Files over
   1 MiB and Debian's own files under `/usr` are not searched for credentials.
   The build runs this on its export, and the publishing job again on the accepted
   archives.
3. **By awman** (`boundary-agent-images`): the exact archives go through awman's own
   archive import, up to the builtin runtime's import; a second test proves that a
   changed archive is refused.

`boundary-agent-images` is in no gate: `images.yml` and `images-check.yml` name it
explicitly and grant `agent-images=<dir>`, a directory of OCI layout archives. A
missing archive is `BLOCKED`, never a pass.

`unit-xtask` covers the rest with small synthetic images and a fake registry:

- each finding of the host-side check, and that only an archive with the
  accepted hash is read, into a new folder;
- push by digest, fixed and moving tags, the nightly decision, and that `nightly`
  never moves to an older build;
- that no release tag is written unless every sealed digest is attested, and that
  the dry run checks every pushed image and writes nothing;
- the nightly audit of release tags: moved, missing and unknown tags, missing
  evidence, and a release that is still being published;
- the clean-up plan, incomplete listings and refused deletions;
- the lint rules for the publishing workflows.

`boundary-templates` builds the base template. Real `ghcr.io` behaviour, including
where it stores attestations, and pulling a published image with `awman ready` are
not covered by any suite.

### Broad native diagnostic

```sh
make validate-native
```

runs the registered `native-diagnostic` gate on the host being diagnosed (an
Apple Silicon Mac or a Linux KVM machine). It is not part of a release and has
no remote mode: run it on the host itself, from a clean checkout. It installs
the pinned runner, fetches and verifies the builtin payload, previous
executable and architecture-specific fixtures, compiles the native suites,
captures their expected tests, signs the guest executables on macOS and runs the
guest, boundary, soak and artifact breadth (see the `native-diagnostic` gate in
[cicd.md](cicd.md)). It never runs an agent on the host. It does not
run the release Apple or Docker smokes.

It writes an evidence directory under `target/native-validation/`. Check one
with `cargo xtask native-validation verify DIR` from a checkout of its exact
commit: this checks source inputs, every file digest, complete selection,
successful command records and equality between the independently enumerated
tests and passing JUnit. Missing, duplicated, skipped, blocked, failed or
substituted results fail verification, and so does evidence for another
revision. A missing historical Linux predecessor is reported as blocked, never
as a passed upgrade: only the suites that need it are blocked, every
independent registered suite still runs, and the diagnostic as a whole ends
BLOCKED (exit 2; a failed suite takes precedence with exit 1).

The diagnostic is the only route to per-agent guest behavior,
builder and strategy matrices, guest soak, Apple and Linux Docker/registry/Git
boundaries and Linux replacement coverage. Nothing schedules it. A single run
measures execution time; it does **not** establish p95 latency or long-term
flake rate, cannot authorize release publication and does not satisfy the
release command's separate provenance requirements.

### Coverage entrypoint

`cargo xtask test coverage` instruments the full workspace inventory with the
runner's private HOME, XDG and temporary roots. Protocol observer executables
are compiled without LLVM instrumentation so their exact environment and clean
checkout assertions remain meaningful; product libraries and tests stay
instrumented. Missing native hosts, exact artifacts or fixture grants remain
blocked failures. Hosted coverage cannot substitute for an approved native
Apple Containers host.

Each coverage invocation retains its failure records and captured supervised
process output in a distinct directory under `target/coverage-records`, named
by `records_dir` in `coverage-run.json`. The hosted artifact keeps these alongside
fresh JUnit even when coverage fails. Records from concurrent or earlier local
invocations are preserved separately; they do not satisfy the current invocation.

When coverage receives an explicit Docker endpoint grant, it allocates the same
unarmed, CLI-pinned ownership reservation used by native kits before running the
workspace. The artifact test must still prove the reserved names are absent,
arm the reservation and audit its actual resources. Coverage reconciles only
those reserved resources afterward; leaked objects or unverifiable cleanup fail
the invocation and retain its private root for recovery. The invocation record
includes the reconciliation error and retained root. No reservation is allocated
without that endpoint grant, and no missing native capability becomes a pass.

Coverage consumes the Linux shipping job's exact executable from the same workflow
and source, instead of compiling it twice. Independent job-output digests bind
both binary bytes and provenance; the consumer verifies the source, tree, run,
producer attempt and build before making the downloaded file executable. The
coverage job retains its declared 90-minute budget and complete workspace selection.
Guest OCI lookup accepts the manifest's architecture-specific fixture ID and the
native kit's verified logical projection; fixture bytes and digest checks remain
unchanged.
