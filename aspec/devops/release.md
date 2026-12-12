# Release operator runbook

A release is one command run from the Apple Silicon release Mac:

```sh
make release                        # SBX smoke on this Mac
make release LINUX_HOST=user@host   # also the SBX smoke on that Linux host
```

It starts the hosted CI gate and the four asset builds together, runs the
required checks on exact attested bytes on this Mac and a Linux host (four
native checks, the Mac SBX smoke and, when `LINUX_HOST` is given explicitly, the
Linux SBX smoke: five or six real-host checks; see
[SBX host selection](#sbx-host-selection)),
seals one draft release, asks once for confirmation, then lands the release
commit on `main`, tags it, publishes the draft and verifies the public bytes
anonymously. After any stop, the recovery is the same command again, with the
same `LINUX_HOST` and `DECIDED_AT` if the attempt was started with them (the
recovery line of the output names anything else it needs): completed work is
kept and only unfinished work is repeated.

The target is verified publication in under one hour from the release decision
(`DECIDED_AT`, taken before version, notes and documentation preparation), with
no runner registration, no organization setup and no manual merge. Without
`DECIDED_AT` only the interval from admission is known, and that interval cannot
qualify the decision-to-publication target. The target is an engineering
allocation and an ongoing goal, not a measured guarantee. Measured timings, how they
were taken and what remains unmeasured are recorded in
[release-measurements.md](release-measurements.md).

## Release invariants

- The tag is plain `vX.Y.Z`, matching `Cargo.toml`. Pre-release suffixes are
  refused.
- Four assets are built once each, by hosted `release.yml` jobs checked out at
  the release commit R: `awman-linux-amd64`, `awman-linux-arm64`,
  `awman-macos-arm64` and `awman-windows-amd64.exe`. Each carries a GitHub
  build-provenance attestation naming `release.yml` and R. The same bytes are
  smoke-tested on their hosted OS, uploaded to the draft, re-read before
  publication and downloaded anonymously afterwards.
- Every check on real hosts is required and has no waiver flag: the signed
  offline boot plus persisted-state upgrade of the macOS asset, the Apple
  Containers smoke on the Mac, the offline KVM boot and the Docker smoke of the
  Linux amd64 asset on the Linux host, the Mac SBX smoke and, once selected by
  an explicit `LINUX_HOST`, the Linux SBX smoke. A missing, blocked, short,
  timed-out, stale, unbound or failed result prevents sealing. A blocked check
  never falls back to another runtime or another host, and a selected check is
  never dropped by a later invocation.
- Publication evidence is **sealed** before confirmation: `SHA256SUMS`,
  `release-evidence.json` and `seal.json` freeze every asset digest, the CI run,
  the native results, the commit, tree and plan. The confirmation, the tag
  message and the published release all name the same seal digest.
- R is validated first and landed unchanged: fast-forward when `main` has not
  moved, otherwise a server-side merge commit. There is no squash, so the tag
  points at exactly the commit whose bytes were built and booted. Unrelated
  movement of `main` is tolerated; a merge conflict or a change to the
  publication policy blocks with a named reason.
- A published tag and published assets are never moved, replaced or deleted. A
  bad release is superseded by a new version.
- Nothing runs an agent on a host. The boot, Apple Containers and Docker checks
  run a synthetic agent only inside a guest or container started by the exact
  asset; every host mount lies in the check's private state and no parent of the
  private test repository is mounted. The SBX smoke runs a shell in a disposable
  sandbox and a preparation-only `awman ready`; it runs no agent or provider
  task. No GitHub token or provider key is sent to the Linux host. No
  self-hosted runner executes repository workflows.

## Prerequisites (the prepared environment)

`make release-doctor` checks the prerequisites below for the current commit
without starting a release. **Its default is deliberately narrower than it used
to be: read-only inspection.** It creates no sandbox, container, claim,
journal, lock, remote branch or ledger, and every operation row reports
`NOT EXERCISED`. This is an intentional change of contract: an inspection reads
facts and must not read as readiness. There are three explicit
[doctor modes](#doctor-modes-and-probes) (inspect, `EXERCISE=1`,
`EXERCISE=1 REPAIR=1`). `make release` runs the shared *exercised* admission
itself and stops at the first failure, before anything is pushed or dispatched,
so a separate doctor run is never a step of a release. Neither an inspection nor
an exercise replaces a check: image loading, building and sessions are first
proven by the check on the exact attested bytes.

**Source fixture configuration and admission cost**

Release admission deliberately does not compile the source fixture resolver
regression: measured Cargo invocation cost exceeded the 30-second admission
threshold (192 seconds initially, 338 seconds on a contended repeat with
recompilation). Its report says `source.fixture-configs: NOT EXERCISED` and
names the retained coverage. `make release-doctor EXERCISE=1` can explicitly run
that source check within its 420-second budget; it is optional.

The registered `component-data` suite still runs the actual fixture documents
through the production resolver in the local and PR gates and on main. Main is
an advisory, nonblocking destination relative to release publication. Required
hosted `artifact-entrypoints` still validates fixture configuration through
every exact candidate, including Windows and ARM64. Residual risk: a fixture
shape defect in unmerged release source can be discovered after hosted builds,
instead of during admission. It still prevents publication; no exact-asset
fixture gate is skipped. This is an explicit cost/coverage tradeoff under
Tenet 4, not missing infrastructure treated as success.

**Repository and GitHub**

- `gh` is authenticated as a maintainer who can push branches and tags,
  dispatch workflows, read Actions runs and artifacts, verify attestations and
  create and edit releases. Repository write is enough; organization
  administration is not needed. Branch and tag rules are the maintainer's
  choice; preflight reports a rule this login cannot satisfy
  (`publication-policy-denied`). The login must also be able to read the
  branch rules and tag rulesets: unreadable or hidden rule data is
  `publication-policy-unknown`, never treated as unrestricted.
- `origin` is the canonical repository. `release.yml` and the current `ci.yml`
  are active on the default branch. This is one-time rollout work, not a
  per-release step.
- The reviewed fixture pins in `ci/gates.toml` are published, including the
  architecture-specific amd64 guest fixture. A pin still marked pending blocks
  with `pin-pending`; nothing substitutes a locally built fixture. A maintainer
  can publish, verify and commit both architecture pins beforehand with
  `make fixtures-pin` on a clean branch based on `origin/main`.

**Release Mac (Apple Silicon)**

- Hypervisor.framework, `codesign`, `sandbox-exec`, Git, the pinned Rust
  toolchain, free disk for the expanded native kits, payload, fixtures and VM
  state, and a short private temp root under `/private/tmp` so guest socket
  paths stay under the 103-byte limit.
- Apple Containers: the `container` CLI on `PATH` and its system service
  running (`container system start`; `container system status` succeeds). See
  [docs/11-runtimes.md](../../docs/11-runtimes.md#apple-containers).
- Docker Sandboxes: `sbx` **0.54.0 or newer** on `PATH`, signed in with
  `sbx login` as the account running the release, so that
  `sbx --no-input ls --json` succeeds. The release uses this existing login; no
  dedicated identity, API key or environment export is needed.
- A Docker Engine and `python3` are not used on the Mac.

**Experimental Docker Sandboxes**

SBX is enabled in shipping builds on Apple silicon macOS and Linux x86_64
after the accepted native developer smoke. `make release` runs the
[release SBX smoke](#what-each-smoke-proves) on the
[selected hosts](#sbx-host-selection): always this Mac, and the Linux host when
`LINUX_HOST` is given explicitly. `make validate-sbx` remains the separate
current-session developer diagnostic (add `LINUX_HOST=user@host` to include
Linux). It proves the shell lifecycle only; its report is not release evidence
and cannot satisfy the release's exact-asset readiness.

The deeper `artifact-sbx-smoke` provider suite and its native kit declaration
remain registered as opt-in diagnostics, outside the release plan and hosted
asset build. They retain their dedicated identity, provider-key, strict cleanup
and evidence requirements when selected. `make release` needs no API keys,
dedicated identity or credential provisioning.

**Linux host (x86_64 GNU)**

- Reachable over noninteractive SSH as `LINUX_HOST=user@host`, with read/write
  `/dev/kvm`, Git, a glibc compatible with the kit tools, `setsid`, `tar`,
  `curl`, `ps`, `timeout`, `sha256sum`, `flock`, `mktemp` and the other usual coreutils, working
  kernel seccomp offline enforcement and at least 4096 MB free under `/tmp`.
- A Docker Engine on that host, usable by the SSH account without a password:
  `docker` on that account's noninteractive `PATH` and `docker version`
  reaching a server. The Docker smoke uses `DOCKER_HOST` from the SSH account's
  environment, otherwise `unix:///var/run/docker.sock`. Admission probes that
  same endpoint, ignoring Docker context, config-directory and API-version
  overrides just as the kit does. For an engine normally selected through a
  context, set `DOCKER_HOST` in the SSH account's noninteractive environment.
- No Cargo, checkout or GitHub credential is needed on it.

`LINUX_HOST` is stored in `git config --local awman.release.linuxHost` after
the first successful preflight; later runs may omit it for the KVM and Docker
checks. The saved value never selects the Linux SBX smoke; only an explicit
`LINUX_HOST` on the invocation that starts an attempt does.

**Linux host, additionally, when the Linux SBX smoke is selected**

- `sbx` **0.54.0 or newer** on the SSH account's noninteractive `PATH`, signed
  in with `sbx login` as that account (`sbx --no-input ls --json` succeeds over
  SSH). The release uses this existing login: no provider key, separate
  identity, checkout or Rust toolchain is needed on the host.
- **Git 2.32 or newer** (older versions ignore the settings that isolate the
  private readiness repository), and `uname`, `setsid`, `timeout`, `sha256sum`,
  `base64`, `awk`, `sed`, `cat`, `cmp`, `tr`, `grep`, `head`, `wc`, `date`,
  `env`, `mktemp`, `mkdir`, `rm`, `chmod`, `ln`, `sleep` and `readlink` on that
  `PATH`.
- A Docker Engine with Buildx whose **running** builder for that account can
  **export an OCI image**. A Buildx `docker`-driver builder on an engine without
  the containerd image store cannot; the release reports this before anything is
  dispatched (`sbx-oci-export-unsupported`, see
  [Repairing a blocked check](#repairing-a-blocked-check)). Either an
  OCI-capable builder (for example a `docker-container` driver builder the
  operator creates and selects for that account) or Docker Engine's containerd
  image store satisfies it. Which change to make is the operator's decision;
  the release creates no builder and does not start a stopped one.
- The release never changes the account's Docker context, default builder or
  `~/.docker` configuration, and prunes nothing. Docker is still not needed on
  the Mac.

Run the release with no Git routing variables (`GIT_DIR`, `GIT_WORK_TREE` and
the like) set on the Mac. On the Linux host the SBX payload unsets every `GIT_*`
variable and uses no global or system Git configuration, so the SSH account's
environment cannot route its private readiness repository elsewhere.

### Doctor modes and probes

These inspections run in every mode, are read-only and report `inspected`:

| Probe | What is checked | Bound | Stop code |
|---|---|---|---|
| Mac boot host | Hypervisor.framework, tools, socket path, 4096 MB free, pinned downloads | | `mac-host` |
| Apple Containers | `container system status` | 20 s | `apple-service-unavailable` |
| Linux boot host | architecture, `/dev/kvm`, tools, seccomp, free disk | SSH connect 8 s | `linux-host-unreachable`, `linux-host-prerequisite` |
| Linux Docker | architecture, tools, free disk, `docker version` reaching a server | 20 s | `docker-daemon-unavailable`, or the Linux host codes |
| Mac SBX | CLI fingerprint, `sbx --version` at least 0.54.0, `sbx --no-input ls --json` | 20 s per command | `sbx-smoke-blocked`, with the reason code in the message |
| Linux SBX (only with an explicit `LINUX_HOST`) | architecture, required tools, CLI fingerprint and version, `sbx --no-input ls --json`, Docker server and Buildx, the builder's name and driver and the engine's image store | SSH connect 8 s, 20 s per command | the Linux host codes, or `sbx-smoke-blocked` with the reason code in the message |

A host taken only from `awman.release.linuxHost` gets the Linux boot and Docker
probes and no SBX probe. One failing boundary is reported, the first in this
order: reachability, operating system and architecture, tools, `sbx` presence,
version, login, Docker and Buildx, export capability.

#### Doctor modes

```sh
make release-doctor [VERSION=...] [LINUX_HOST=...]                       # inspect
make release-doctor [VERSION=...] [LINUX_HOST=...] EXERCISE=1            # exercise
make release-doctor [VERSION=...] [LINUX_HOST=...] EXERCISE=1 REPAIR=1   # exercise and repair
```

| Mode | Does | Report labels |
|---|---|---|
| default (inspect) | The read-only inspections above, plus the source-checkout and pinned-fixture diagnostics, which only use private scratch. No service allocation, export or archive build. | `inspected`; every operation `NOT EXERCISED` |
| `EXERCISE=1` | Also the bounded minimal operations of the selected, unfinished obligations ([below](#exercised-versus-inspected-readiness)), each with owned resources and independently verified cleanup. Refreshes the readiness cache, never reads it. | `exercised`, with budgets, cleanup status and proof limits |
| `EXERCISE=1 REPAIR=1` | Also the one scoped [builder repair](#builder-repair) after an eligible failure. | adds the original error and the repair outcome |

`REPAIR=1` without `EXERCISE=1` is a usage error (exit 2) before any state is
touched, and doctor rejects the release-only flags (`SUPERSEDE`, `TAKEOVER`,
`YES`, `DECIDED_AT`, `REHEARSAL_REPO`). Doctor never takes an attempt claim,
journal, publication lock or timing ledger, and never pushes, dispatches or
publishes. Each completed check is persisted atomically as a versioned JSON
report under the state root's `preflight/reports/` (check ID, host and account,
endpoint and CLI identity where known, mode, budgets, timestamps, outcome and
original error, repair slot, owned PIDs, cleanup status and proof limits); older
reports are kept and diagnostic text is filtered. An exercised run holds one
diagnostic lock so two doctors cannot overwrite each other; inspection holds
none.

#### Exercised versus inspected readiness

An **inspection** reads facts: the CLI is present, the service answers, the
login lists. An **exercise** performs the smallest real operation a check will
need and proves only that operation. Neither is release evidence: nothing in
native, SBX smoke, seal or publication reads a doctor report or the readiness
cache, no readiness record converts into a native or SBX result, and a staged
byte is never an attested one.

| Exercise (operation / cleanup budget) | Proves | Does not prove |
|---|---|---|
| `mac.apple.lifecycle` (120 s / 120 s) | An owned image tag, container create, start, exec and exact-resource removal succeed, read back by independent inventory | The candidate's session; the service still running later |
| `linux.kvm.access` (60 s / 60 s) | Private allocation, read/write `/dev/kvm`, a 1 MiB write and digest readback, the cached pinned predecessor's digest, execute bit and `--version` | That a VM boots |
| `linux.sbx.oci-export` (60 s staging and 120 s export / 60 s) | The [export exercise](#linux-export-exercise) on the account's current builder | Which builder `sbx` itself uses |
| `mac.sbx.kit-build`, `linux.sbx.kit-build` (240 s / 60 s) | The pinned, digest-verified predecessor's `awman ready --prepare-only --json` runs with the fingerprinted `sbx` in a private `AWMAN_HOME` and repository; cleanup removes only the claimed sandbox name and owned root | That the candidate's kit builds; that the builder store is still writable now |
| `source.fixture-configs` (420 s, only `EXERCISE=1` in doctor) | The registered production-resolver regression, run in private scratch; a zero-test success is rejected | Hosted exact-asset fixtures, which stay required |

A required environment exercise that lacks a reviewed diagnostic input is
BLOCKED before dispatch, including in explicit doctor exercise mode. Read-only
doctor still labels the operation NOT EXERCISED. Today only the macOS predecessor
is pinned: Linux-selected exercised admission remains BLOCKED until its reviewed
pin and selected-account cache are qualified. This is not Linux builder readiness. Subprocesses are owned: creation is recorded before the process
starts, each owns its process group, deadlines and cancellation kill and reap
it, and cleanup runs under its own budget even after cancellation. A retained,
unreconciled intent is reconciled before any new resource is allocated; cleanup
that cannot be verified stays FAILED (`preflight-cleanup-unverified`) with
ownership kept.

A repair consumes its single restart budget durably before the remote stop.
An unresolved reservation or unreadable history blocks another automatic repair;
it is not treated as an empty history. Production still refuses repair when
service-supported coordination cannot be established.

#### Readiness cache

Only `make release` admission *reads* `<state root>/readiness-cache.json`
(private, 0600); `EXERCISE=1` refreshes it. A hit needs an exactly equal key and
`observed <= now < observed + TTL`. Login, identity, tools, service, free space,
GitHub, source and the OCI export are never cached, and the identity row that
binds a key must itself pass live in the same invocation.

| Cached check | TTL | Bound to |
|---|---|---|
| `mac.apple.lifecycle` | 30 min, **disabled until host/account/service identity is available** | Apple CLI digest and version, endpoint, host, account, service instance and fixture digest. Software version alone cannot identify a service |
| `linux.kvm.access` | 60 min | live boot ID and account, predecessor digest |
| `*.sbx.kit-build` | 30 min, **disabled in production for now** | CLI digest and version, account, builder name, predecessor digest. The SBX login probe exposes no stable authenticated account identifier, so no production SBX reuse happens until one is established |

The key also names the host, endpoint, driver fingerprint, the frozen selection
digest and the served obligation IDs. Only passed, exercised records with
verified cleanup are stored. A failed check or unverified cleanup drops that
host's entries, a runtime failure in a native check or smoke (including a worker error without a
result report) invalidates them,
and a retained unreconciled intent forces a live run. A cached row is labelled
as cached with its observation and expiry time; it does not prove the service is
running now, or anything about the candidate.

Cache updates use a nonblocking local file lock. Unwritable state or contention
falls back to live exercises. If a failure cannot invalidate the cache exclusively,
a private `readiness-cache.disabled` marker disables optional reuse; subsequent
releases continue with live checks. Invalid or overflowing expiry values are
cache misses. None of this state can satisfy a candidate check.

#### Builder repair

Only `EXERCISE=1 REPAIR=1` and `make release` admission may repair, and only one
fault: an SBX kit-build exercise that failed `sbx-builder-storage` (a read-only
or I/O error that names the account's `sbx-kit-builder` or its containerd
store). Plain `EXERCISE=1` records `refused: repair not requested`. Unless every
condition holds, nothing is stopped and the exact operator remedy is printed:

1. a state root exists (repair history and a non-blocking exclusive
   `builder-repair.lock`; held means `sbx-builder-busy`);
2. the failed exercise's cleanup is verified;
3. inspection succeeds and the CLI digest and version equal the identity row
   that passed live in the same report;
4. exactly one row named `sbx-kit-builder`, in a settled known state, and every
   other listed sandbox is owned by this check (any unrelated sandbox refuses);
5. no `still-failing` or `unverified` repair of the same target, account,
   builder and CLI within 24 hours (`builder-repairs/` in the state root);
6. a supported **service coordination fact** excluding a newly starting
   unrelated SBX build. The local lock cannot do that and production cannot
   establish one today, so **automatic restart is refused** and the remedy is
   printed. Live repair stays BLOCKED until a supported mechanism is qualified;
   this is a safety precondition, not a waived check.

When all hold the protocol is: record an intent, re-inspect (busy: refuse),
`sbx --no-input stop sbx-kit-builder` (120 s), inspect, then repeat the failed
exercise **once** in a fresh owned directory. The outcome is `restored`,
`still-failing` (BLOCKED `sbx-builder-storage`, no second restart) or
`unverified`, and the report keeps the original error beside it. There is no
start command, cache or volume deletion, prune, sandbox removal, context or
default-builder change, runtime substitution or login automation. The Linux
Buildx builder used by the OCI export is never repaired, and a product failure
is never retried: the exact-asset SBX smoke only classifies a builder-store
fault as BLOCKED (same generation, resume).

#### Linux export exercise

Read-only facts cannot always prove that a builder exports OCI images. When
Linux SBX is selected, `make release` and `make release-doctor EXERCISE=1`
therefore run one **export exercise** on the Linux host after the inspections
and, for a release, before the attempt is pinned, pushed or dispatched: it records its ownership, creates a
private directory `awman-sbx-release-<random>` under `/tmp`, exports a
`FROM scratch` image with the SSH account's existing builder (120 s bound,
nothing pulled from a registry, no image tagged in the engine), compares the
account's Docker context, current builder and `~/.docker` configuration before
and after, removes what it created and verifies its absence (60 s bound).
Removal does not reach the builder's own history and build cache: the exercise
leaves an entry there, and the release prunes nothing.

The exercise proves only that this builder's Buildx can export an OCI image. It
does not show which process or builder `sbx` itself uses during readiness, which
has not been observed on a real host.

The result is kept in the private state under `sbx-admission/`, and a completed
one is reused while the host, `sbx` identity and builder are unchanged. An
export failure stops with `sbx-smoke-blocked` and the missing prerequisite
before any hosted work starts. An SSH timeout or loss is BLOCKED
`linux-host-unreachable`; the ownership record is kept and reconciled before the
exercise is tried again, and there is no automatic retry. Docker state that
cannot be read before the export is BLOCKED `linux-host-prerequisite`. A changed
global Docker setting, state that cannot be read back afterwards, and cleanup
that cannot be verified are terminal. Default `release-doctor` says that export
capability is not proven.

#### Admission scope

`make release` runs one shared exercised admission for the *unfinished*
obligations of the frozen selection. A host whose checks have all finished is
not touched, and publication or verification of sealed checks needs no finished
native host. Source, version and ref admission comes first and is unchanged; the
exercised admission completes before a new claim, source push or dispatch, and
its report digest is kept in the journal. Command bounds are unchanged (tools
and services 20 s, GitHub 120 s, host supervisor 60 s, SSH connect 8 s, remote
SBX identity 200 s, pinned download 900 s per input) and the exercise budgets are
those listed above. The advisory `github.runner-capacity` read is bounded to 30 s
in total; it never blocks, is never readiness or exact CI evidence, and a failure
to read it is displayed rather than hidden. Main and nightly lines have their own
advisory heading and cannot satisfy a native obligation. No other broad native
diagnostic, provider task or self-hosted-runner administration is a prerequisite.

**Release prep**

Version, `Cargo.lock`, documentation and `docs/releases/vX.Y.Z.md` (no
placeholder) are committed, by the `release-prep` skill, on a clean `main` or
`release/vX.Y.Z` checkout whose base `origin/main` is an ancestor of HEAD.
`VERSION` defaults to the `Cargo.toml` version at HEAD.

## Release checks on real hosts

| Check id | Host | Attested asset | Mechanism | Required |
|---|---|---|---|---|
| `native.macos-arm64` | release Mac | `awman-macos-arm64` | native kit: signed offline boot and upgrade | always |
| `native.macos-arm64-apple` | release Mac | `awman-macos-arm64` | native kit, suite `artifact-apple-smoke` | always |
| `native.linux-x64` | Linux host | `awman-linux-amd64` | native kit: offline KVM boot | always |
| `native.linux-x64-docker` | Linux host | `awman-linux-amd64` | native kit, suite `artifact-docker-smoke` | always |
| `sbx.macos-arm64` | release Mac | `awman-macos-arm64` | release-owned SBX smoke | always |
| `sbx.linux-x64` | Linux host | `awman-linux-amd64` | release-owned SBX smoke over SSH | when `LINUX_HOST` was explicit as the attempt was pinned |

All of them are in addition to the hosted `release` gate and the hosted
exact-byte smoke of all four assets. The declarations live in `ci/gates.toml`
(`[release.native.*]` and `[release.sbx_smoke.*]`, the Mac entry with
`selection = "always"` and the Linux entry with
`selection = "explicit-linux-host"`); the manifest policy rejects any other
host, asset, selection or step list for these checks. The release plan lists
both SBX declarations for every attempt; the attempt's frozen selection decides
whether the Linux one is required. Once selected it is required like every
other check: there is no waiver and it contributes to the seal and to the
release timing. `make validate-sbx LINUX_HOST=user@host` stays an optional
shell-lifecycle diagnostic and is not a substitute.

### What each smoke proves

**Apple Containers and Docker.** The attested kit runs the attested asset with
`runtime.kind` set to `apple` or `docker`, in a private repository and private
awman state:

1. The pinned guest fixture is loaded from local bytes under a tag reserved for
   this run. Nothing is pulled from a registry.
2. `awman ready --prepare-only --json` prepares the project and agent images and
   reports ready.
3. `awman exec prompt -n --agent claude` starts a real container. A synthetic
   shell script, mounted read-only as the agent, must report the prompt and a
   Linux guest, write to stderr and exit 37.
4. While the container runs, its host mounts are inspected: the private
   repository is mounted, no parent of it is, and every source is inside the
   check's private state.
5. The run's containers and images are removed and verified absent.

It does not prove real agents or providers, authentication, registries,
networking policy or broader runtime behaviour.

**SBX.** With the host's existing login, the smoke records the `sbx` path,
version and digest, then runs the steps `version`, `session`, `create`,
`inspect`, `exec`, `run`, `stop`, `restart`, `remove` and `cleanup` on a new
shell sandbox named `awman-release-<random>`: Linux guest execution, a private
workspace round trip through both `exec` and `run`, restart, removal and
verified absence. It then runs
`awman ready --agent claude --prepare-only --json` through the exact asset, with
`runtime.kind = "sbx"`, authentication mode `none`, credential refresh
disabled, a new empty-commit repository and a private `AWMAN_HOME`. `AWMAN_*`
and a fixed list of provider and GitHub credential variables are removed from
its environment, and the fingerprinted `sbx` directory is first on `PATH`. The
result must be ready on the SBX runtime. The smoke never runs `sbx login` or
`sbx logout`, reads no provider key, passes no secret to a sandbox and removes
only names and directories it recorded as its own.

Status, the confirmation summary and the sealed evidence state this limit:

> Release SBX smoke: logged-in CLI, shell sandbox lifecycle, guest execution,
> workspace sharing and exact-asset readiness. It does not prove provider
> authentication, effective agent policy or a successful provider task.

No Windows or Linux arm64 SBX support follows from it. The provider suite
`artifact-sbx-smoke` (`native.macos-arm64-sbx`) is a different, optional
diagnostic.

### SBX host selection

The Linux host for the KVM and Docker checks is the explicit `LINUX_HOST` if
one is given, otherwise the saved `awman.release.linuxHost`. Both select those
two checks identically. The SBX selection is decided separately, once, when an
attempt is admitted:

| At admission | KVM and Docker run on | SBX smoke runs on |
|---|---|---|
| explicit `LINUX_HOST=h`: the Make variable, an exported environment variable, or `--linux-host h` (nonempty) | `h` | this Mac and `h` |
| no explicit value, saved `awman.release.linuxHost = h` | `h` | this Mac only |

The selection and the destination are frozen in the journal, in the remote
claim and in the evidence (each SBX binding, and `sbx_selection`, `linux_host`
and the gate lines of the sealed `release-evidence.json`). No later invocation
adds, drops or moves a required check:

| Frozen selection | Resume input | Behaviour |
|---|---|---|
| Mac only | no explicit `LINUX_HOST` | Continues with Mac SBX and the frozen KVM/Docker host. |
| Mac only | explicit `LINUX_HOST` | Stops with `sbx-selection-changed`: the selection is not expanded. Omit `LINUX_HOST`, or use `SUPERSEDE=1` before sealing. |
| Mac and Linux `h` | the same explicit `h` | Continues; only verified evidence is reused. |
| Mac and Linux `h` | no explicit `LINUX_HOST`, Linux SBX not passed | Stops with `sbx-selection-changed` and the exact command, `make release VERSION=vX.Y.Z LINUX_HOST=h`. |
| Mac and Linux `h` | no explicit `LINUX_HOST`, Linux SBX passed | Continues. The Linux check stays required: its raw evidence is re-verified and its `sbx` identity re-read on `h`. Omission is not deselection. |
| either | a different KVM/Docker or SBX destination | Stops: `sbx-selection-changed` for a different explicit SBX host, `linux-host-changed` for a different KVM/Docker destination, including when results have already passed. Restore the destination, or use `SUPERSEDE=1` before sealing. |

`sbx-selection-changed` is reported before `linux-host-changed`, and its
recovery line names the exact command for this attempt. `SUPERSEDE=1` is the
only way to change the selection: it reconciles what the unsealed attempt owns
(on its frozen hosts), archives it and admits a new attempt whose selection
comes from that invocation's explicit input. A sealed or tagged attempt cannot
be superseded and its selection cannot change.

An attempt keeps the plan it pinned. Upgrading the controller never widens a
Mac-only attempt. An attempt pinned with a Linux SBX selection by earlier
tooling resumes under these rules; its passed Linux evidence is reused only if
the pinned plan, the current acceptance rules, source, asset, CLI identity, age
and raw files all verify, otherwise it needs `SUPERSEDE=1`. A plan that does
not declare `sbx.linux-x64` cannot be combined with an explicit `LINUX_HOST` on
a new attempt (`manifest-stale`).

### Scheduling and deadlines

Each check starts once its asset (and, for a native check, its kit) is
verified, while hosted work continues. The controller runs at most two of these
checks at once per host, SBX smokes included. Different hosts run in parallel.
The Linux SBX smoke additionally waits until the Docker smoke on that host has
finished, so on the Linux host the KVM boot and the Docker smoke run first and
the SBX smoke takes the slot Docker frees.

| Check | Deadlines |
|---|---|
| Apple and Docker smoke | test suite 420 s, kit run 480 s, controller 780 s; kit service commands 20 s each; owned-object cleanup 120 s |
| Mac SBX smoke | whole check 1080 s; `create` 300 s and other lifecycle steps 60 s; readiness 420 s; lifecycle as a whole 600 s |
| Linux SBX smoke | whole check 1080 s; `create` 300 s and other lifecycle steps 60 s; readiness 420 s; asset upload 300 s; stage and listing 60 s |
| Linux export exercise (before dispatch) | export 120 s; cleanup 60 s |
| Other admission exercises | Apple lifecycle 120 s / 120 s; KVM access 60 s / 60 s; SBX kit-build 240 s / 60 s; doctor-only source fixture 420 s (see [exercised readiness](#exercised-versus-inspected-readiness)) |
| Native SSH staging | blob receive (upload) 1800 s; blob query and use 180 s; eviction 60 s; fixture fetch 960 s; start and collect 300 s each; cleanup 180 s; worker drain on interrupt 10 s |
| Hosted runner acquisition | a warning after 900 s without an acquired runner; the hosted ceiling and GitHub's terminal decision are unchanged |
| Release asset upload and readback download (not a check) | 900 s per file; other GitHub API calls 120 s |

A hosted job that GitHub ends without ever acquiring a runner is reported as
unacquired (a source-observed acquisition wait, never a fast queue). It is
rerun automatically once per item and generation, and the reservation is written
before the request, so a controller restart cannot reset the limit. Completed
targets are kept. If the rerun is exhausted the stop names the run: inspect
capacity, rerun its failed jobs on GitHub, then run the same command. A failed
exact product check is never retried into green.

An Apple or Docker run that exceeds its deadline after the service was admitted
is FAILED. An SBX readiness or whole-check deadline, or a lifecycle step
deadline from `create` on, is FAILED. A preflight probe, or an SSH stage or
upload that cannot reach the host, is BLOCKED, as is a lost SSH connection.
Cleanup steps keep their own deadline after the overall deadline or an
interrupt. Commands the controller and kit bound are killed with their process
groups. The SBX check's budget is measured to the end of the check, not of the
cleanup audit that follows; stopping and removing a Linux check's remote objects
is bounded at 305 s.

When SSH loses the Linux check's response after the remote worker was
dispatched, any receipt that did arrive is read first, and a product failure
recorded there stays FAILED. Otherwise the controller reconciles independently:
only if it proves the worker stopped and the claimed sandbox names and remote
directory absent is the check BLOCKED `linux-host-unreachable` and run again by
the same command. A host that is still unreachable stays BLOCKED with the
ownership record kept. Cleanup that cannot be verified is FAILED.

For SBX, a prerequisite found before `create` is BLOCKED; a defect from `create`
on is FAILED, and a cleanup failure takes precedence. A final cleanup listing
that cannot be obtained before any resource was created is BLOCKED and keeps
the ownership record. Once creation has begun, an unverifiable cleanup is
FAILED and retains the intent for reconciliation.

### Native staging and reuse

The remote launch supervisor carries the owned root identity before extraction.
After a lost pre-handshake response, reconciliation stops that supervisor and
its descendants before reusing the allocation.

Per-digest account locks serialize fixture acquisition and coordinate blob use
with eviction across controllers. Fixture downloads use private temporary files,
verified bytes and atomic rename; run-private copies are verified again. Lock
waits remain inside the existing transport deadline; eviction skips busy locks.

An SSH check's upload, fetch and start run in one owned worker per check, never
on the controller thread. A check that is staging holds its host slot but does
not stop other results from being collected, status from updating or an
interrupt from being acknowledged. `release-status` and the progress line show
the stage (`queued`, `staging`, `running`, `collecting`, `cleanup`, `done`), its
blob list, bytes and cache use. Per controller process at most two uploads run
at once; two checks that need the same bytes on the same host upload them once.

Reusable bytes are cached per SSH account under
`~/.cache/awman-release/blobs/sha256/<digest>`: immutable, private, and identified
only by SHA-256 (the asset's build digest and the attested kit archive digest).
A blob is re-verified when queried and again when used; a mismatching entry is
quarantined and uploaded again, never used. Each check still gets private,
mutable copies and its own evidence directory, so reuse never shares state.
The controller re-hashes the local file before any upload, uploads over a
dedicated compressed connection, and after a lost response asks the host once
instead of uploading twice. Unused blobs are evicted by age before the first
upload of an invocation and never as part of a run's cleanup. A blob removed by
another controller on the same account between query and use fails that check as
`linux-host-prerequisite`; the check is deferred, never accepted, and resume
stages it again.

Kits omit the duplicate `tests.tar.zst` (the extracted payload is shipped) and,
on Linux, debug information of the shipped ELF files (the pinned `cargo-nextest`
is untouched). The job log prints a `kit-pack:` line with the archive and
per-directory bytes; no size reduction has been measured yet. A predecessor
that is not owner-executable, has the wrong digest, is a link or has an unsafe
name is refused before any upgrade test. Resume adopts a recorded start rather
than starting twice, and a staged or started state is never a result.

An explicit `AWMAN_TEST_TMPROOT` must be an absolute, existing, writable
directory short enough for guest sockets (103 bytes on macOS, 107 elsewhere);
otherwise the run stops `BLOCKED[tempdir]: AWMAN_TEST_TMPROOT=<path> is <reason>`
and nothing is replaced silently. Without it, an overlong ambient `TMPDIR` is not
used as the socket root.

### Evidence binding and the seal

- **Apple and Docker** use the native kit path: attested kit, exact test
  inventory, JUnit, runner log and command exit, bound to commit, tree, asset
  and kit digests. The result also records the service identity (CLI path,
  digest and version, service or server version, Docker endpoint) and a hashed
  host name, and binds by SHA-256 the ownership reservation
  (`runtime-owned.json`), the session and mount audit (`runtime-smoke.json`)
  and the independent cleanup audit (`runtime-reconcile.json`). A pass needs the
  attested asset, the expected guest output and exit, private mounts, an observed
  running container and zero leaked or remaining objects. A changed service CLI,
  or an object that survived its test (even if cleanup then removed it), is
  FAILED.
- **SBX** evidence is kept per host in `sbx-smoke/<id>/` in the private state.
  `binding.json` binds commit, tree, manifest, plan and policy digests, the
  asset and its attested digest, target, SSH destination, selection digest, step
  list, readiness agent, minimum CLI version and deadlines. `report.json` lists
  the digest of every other file. Verification re-derives the pass from the raw
  files: the exact step set with every exit zero, matching guest witnesses,
  readiness on the exact asset, an unchanged CLI, verified absence and a
  duration within budget. Anything missing, extra, modified or unbound is
  `sbx-smoke-invalid`.
- The seal requires a passed record for every native check and for every
  selected SBX smoke (the Mac, and the Linux host when selected), re-verifies
  their raw files, applies the evidence age limit to each and re-reads each
  selected host's `sbx` version and digest.
  `release-evidence.json`, covered by the seal digest, carries the native
  records (with `service`), `sbx_selection`, `sbx_smoke`, `sbx_limits` and one
  gate line per check; Linux SBX reads its outcome when selected and
  `not-selected` otherwise. Raw directories stay in private state.

## The command

```sh
make release [VERSION=vX.Y.Z] [LINUX_HOST=user@host] [YES=1] \
             [SUPERSEDE=1] [TAKEOVER=<owner-id>] [REHEARSE=1] \
             [DECIDED_AT=<RFC 3339 time>] [REHEARSAL_REPO=<owner/repo>]
```

`DECIDED_AT` records the release decision, taken before version, notes and
documentation preparation, for example `DECIDED_AT=2026-12-01T09:00:00Z`. The
one-hour target is measured from it to the first durably recorded
anonymous-verification receipt, across pauses, recovery and `SUPERSEDE=1`.

Record it first, then prepare:

```sh
make release-decide VERSION=vX.Y.Z [DECIDED_AT=<RFC 3339 time>]
```

`release-decide` (`cargo xtask release decide --version vX.Y.Z [--decided-at
RFC3339] [--rehearse | --rehearsal-repo OWNER/REPO]`) writes a private
`decisions/<mode>-<version>.json` in the state root and a provisional preparation
interval, then prints the `DECIDED_AT` to use and the release command, including
the rehearsal mode. Production, rehearsal and disposable decisions are separate;
legacy records are read only for their original mode. A local decision-store
lock prevents concurrent writers from replacing the first identity and makes
preparation closure idempotent during concurrent startup. Without
`DECIDED_AT` it takes the current time. The first spelling is retained exactly;
repeat it unchanged (equivalent spellings are accepted). Every invocation of
the release, including resumes and `SUPERSEDE=1`, should still pass the same
value: a contradictory explicit value is refused with `usage`, and an omitted
one is recovered from the decision record or the claim, so a lost local journal
does not rewrite the clock. The interval from decision to first admission is
the preparation time. A lineage whose decision was first captured at admission
(no earlier `release-decide`) is ineligible for preparation and publication
timing claims, and lost history stays incomplete. A release without any decision
works normally and reports the interval from admission, separately labelled;
that interval is not a decision-to-verification measurement and cannot qualify
the target.

A release that takes longer than 60 minutes (from the decision, or from
admission when no decision was recorded) still finishes, but the output, the
confirmation summary, `release-status` and `timings.jsonl` mark the performance
target **MISSED**. That live marker counts whole elapsed minutes above 60; the
[timing report](#release-timing) counts exactly 60 minutes or more as not under
an hour.

| Phase | What happens |
|---|---|
| preflight | Admit the checkout (branch, clean, version, notes, no existing tag or release, base ancestry), then the shared [exercised admission](#admission-scope) of the unfinished obligations: tools, GitHub capabilities, workflows, both hosts, Apple Containers, Docker, Mac SBX, pins and the minimal exercises (Apple lifecycle, KVM access, SBX kit-build, and with Linux SBX selected its prerequisites and the export exercise), with at most one scoped [builder repair](#builder-repair). Cached readiness may serve a still-valid exercise. |
| pin | Pin R, its tree, the release plan bytes, policy digest, SBX selection and Linux destination, then create the remote ownership claim. |
| push | Push R to `release/vX.Y.Z`, never forced. |
| dispatch | Start the CI `release` gate (or reuse authenticated passing evidence for exactly R) and the four asset builds, each with a durable idempotency key. |
| collect | Verify CI evidence; per asset verify the attested bytes, the build record and the native kit. One automatic rerun of a classified infrastructure failure per item: a lost runner, or a failed step that the workflow at R defines as transport (checkout, toolchain setup, artifact upload/download, attestation); any other failed step is a product failure. Native checks and SBX smokes start as soon as their inputs verify. |
| native | Finish the four native checks and the selected SBX smokes and verify their raw results. |
| seal | Re-authenticate the retained hosted evidence (verified CI record, every `build.json` and asset digest; missing files are recovered from the pinned run and artifact IDs, never rebuilt), the native results, the SBX evidence and the live SBX CLI identity, then create or adopt the owned draft, upload and reconcile the assets, write the seal. |
| confirm | Print the summary and ask for `y`. `YES=1` answers it. |
| land | Fast-forward or server-side merge R into `main`. |
| tag | Create the annotated tag `vX.Y.Z` at R carrying the seal digest. |
| publish | Turn the draft into the latest release. |
| verify | Download every asset anonymously, compare to the seal, `SHA256SUMS` and attestations, write the receipt. |
| cleanup | Remove kits, the controller checkout and verification copies. |

### Homebrew tap

`prettysmartdev/homebrew-tap` updates its `awman` formula independently of this
release command. A scheduled workflow in the tap reads the latest published
stable release, compares the three supported Homebrew asset digests with
`SHA256SUMS`, verifies each asset's build attestation against the release tag
commit and `release.yml`, and tests installation on Apple Silicon macOS and
both Linux architectures before committing the formula to the tap's `main`.
The workflow uses only the tap repository's own `GITHUB_TOKEN` to write that
commit. It cannot change a release, tag or asset. Tap update failures are
reported by that workflow and do not invalidate an already verified awman
release; the next scheduled run retries the update.

### The publication confirmation

Before the irreversible steps the command prints one summary: version, R,
landing mode, the four asset digests with attestation status, CI evidence (reused
or new), each native result, each selected SBX result with its host, CLI
version and digest, an explicit line when Linux SBX was not selected, the SBX
limits sentence, the seal digest, the age and result of the latest `main` and nightly
CI as **advisory** lines (they never block), and elapsed time. Type `y` to continue. Any other answer stops with `not-confirmed`; run
the command again to be asked again. `YES=1` skips the question for
unattended runs. The confirmation is recorded against the seal digest, so a
changed seal is asked about again.

### Output and exit codes

The command flushes phase start, finish, resume and block events to the terminal,
with elapsed time, version, short commit, phase log and timing ledger locations.
During long phases it prints changed CI, asset, job and native status as it is
observed, including Actions run links and active steps when available. A
heartbeat appears at least every 30 seconds while a phase is running, including
during a blocking service call. Evidence verification and draft reconciliation
report each item; uploads include file sizes. The only private paths printed are
the operator's phase log and timing ledger locations, and in `release-status`
the attempt directory named in its timing report command. Credentials, tokens,
raw command output and other private paths remain in the private attempt state.
The publication prompt has a prominent heading.

A successful run ends with the elapsed minutes since the decision (or since
admission), any **MISSED** line, the number of invocations and their controller
time, each phase's duration and the `timings.jsonl` path. If the ledger could not
record everything, it also prints `timing: INCOMPLETE (<reason>)`, and a failed
write warns once with `release: warning: timing …`. These concern the measurement
only: they never change the release result, its recovery or its exit code.

On any stop, preceding progress messages are permitted. The final two lines
are exactly one primary error and its recovery instruction:

```
release: BLOCKED [linux-host-unreachable] ssh build@kvm1 timed out after 8 s
  recovery: start or reconnect the Linux KVM host, then run make release
```

| Exit | Meaning |
|---|---|
| 0 | Verified publication (with `REHEARSE=1`: a complete prepublication rehearsal) |
| 1 | FAILED: a check ran and found a defect |
| 2 | BLOCKED: a prerequisite or infrastructure condition |
| 130 | Interrupted |

Details go to `logs/<phase>.log` in the private attempt state. Every code and
its default recovery are in one table, `xtask/src/release/error.rs`.

## Recovery

`make release` is the only recovery command. It re-runs the exercised
admission for unfinished work, re-probes completed phases (seconds) and
continues at the first incomplete phase, pinned to the same R, plan and
evidence. Nothing is rebuilt or re-run when its result is already valid.

Every stop ends with a `recovery:` line built by one formatter from the attempt's
frozen facts: the exact command, with `VERSION`, the original raw `DECIDED_AT`,
the frozen explicit `LINUX_HOST` (a saved KVM/Docker host is never promoted to an
SBX selection) and `REHEARSE=1` or `REHEARSAL_REPO` where they apply.

- A **transient** stop (host, network, builder, runner, interrupt) is recovered
  by running that command again, which resumes the same generation.
- A **product, source or kit correction** in an unsealed pinned attempt is
  reported as "start one new attempt" and the command carries `SUPERSEDE=1` once.
  A transient stop afterwards resumes the new generation without it; a
  `SUPERSEDE=1` that was interrupted before the successor pinned keeps it until
  then.
- A **sealed or tagged** identity is never given a supersede command: continue
  or choose a new version.
- Supersede reconciles the preflight intents of the old attempt, including any
  for obligations the successor no longer selects, before archiving it.

Copy a ledger you want to keep before `release-abandon`, which deletes it.

| Situation | What `make release` repeats |
|---|---|
| Laptop slept, command interrupted or killed | Nothing; polling resumes against the pinned runs. |
| Classified hosted infrastructure failure | The failed job on retained inputs, automatically once. |
| Host unreachable or lost mid-check | Only that host's unfinished checks after the host is back; a passed result is reused. SBX cleanup authenticates and stops its recorded remote worker before removing its claimed resources. |
| A native check or SBX smoke is BLOCKED | That check, once the prerequisite is repaired. Its earlier evidence directory is kept (suffix `-rejected-` or `-blocked-`). |
| Interrupted during an Apple, Docker or SBX smoke | A native run that is still alive or has finished is adopted; otherwise the check's recorded objects are removed and verified before it runs again. An interrupted SBX smoke runs afresh with a new sandbox name (old directory kept with suffix `-interrupted-`). |
| SSH response lost during the Linux SBX smoke | The worker and its objects are reconciled and verified absent first, then only that check runs again. A recorded product failure or unverifiable cleanup stays FAILED. |
| Ctrl-C or SIGTERM | The signal is acknowledged immediately (within about 25 ms of polling) with the persisted work, intents and deadlines it leaves; owned native workers drain within 10 s; hosted runs continue on GitHub and are named. Nothing completed is repeated; the recovery line gives the exact command. |
| Native upload held, slow or cancelled | Other results are still collected. An interrupted upload leaves its intent and no cache entry; resume re-stages the same allocation and reuses verified blobs. |
| Builder storage fault in an SBX kit-build exercise (`sbx-builder-storage`) | At most one scoped, refused-unless-safe builder repair and one retry of that exercise ([conditions](#builder-repair)); otherwise the stop prints the remedy and the same command is run after the repair. Never `SUPERSEDE=1`. |
| Hosted runner never acquired | One automatic rerun of the failed jobs per item and generation; then BLOCKED naming the run (see [Scheduling and deadlines](#scheduling-and-deadlines)). |
| `SUPERSEDE=1` blocked before the new attempt was pinned | Keep `SUPERSEDE=1`, as the recovery line says, until the new attempt is pinned. It continues as the next generation; the archived attempt is not rebuilt. |
| `sbx` version or bytes changed before the seal | Only that host's SBX smoke; the old evidence is kept with suffix `-previous-`. |
| `LINUX_HOST` given, omitted or changed against the frozen selection (`sbx-selection-changed`) | Nothing. Run the command the recovery line names; see [SBX host selection](#sbx-host-selection). |
| Linux export exercise interrupted or its SSH response lost | The recorded worker and directory are reconciled and verified absent, then the exercise once more; nothing was dispatched. |
| Upload timed out, interrupted or its response lost | Reads the draft back first; a complete, identical asset is adopted, and only an owned incomplete upload is deleted and sent again before the seal. See [Uploads](#uploads). |
| Tag created, publish failed | Publish only; the tag is untouched. |
| Published, verification failed on the network | Verification only. |
| `main` moved | Unrelated movement: fast-forward or merge. A conflict or publication-policy change stops with a single named blocker. |
| State directory lost | Rebuilt from the remote claim and seal; ownership is never invented. A sealed attempt recovers its evidence records and their original completion times from the sealed `release-evidence.json`, so their age is never reset. |
| Receipt, tag annotation or public assets lost after publication | Completed `tag`, `publish` and `verify` are re-probed: a bound receipt and the sealed public assets are required, otherwise read-only verification runs again or the command stops with the named defect. |

A **product failure** (`ci-failed`, `build-failed`, `native-failed`,
`sbx-smoke-failed`, invalid evidence, `verify-mismatch`) is final for that
evidence: fix the cause, commit and run `make release SUPERSEDE=1` to start a new **unsealed** attempt at the new
commit. Rerunning until green is not a policy. A sealed or tagged identity
cannot be superseded; choose a new version.

### Uploads

Each release asset upload, and each readback download, is a byte transfer with
its own 900 s deadline; other GitHub calls keep their 120 s deadline. An
interrupt stops a transfer immediately, and the deadline applies until the
transfer's whole process group has finished. `gh` reports no byte progress, so
the command prints only:

```
<file>: uploading <bytes> bytes (transfer deadline 900 s)
<file>: uploaded <bytes> bytes in <seconds> s
```

A transfer that hits its deadline stops BLOCKED `network` with the file name,
size, deadline and elapsed time. Its remote outcome is unknown, so nothing is
retried inside that invocation. The same `make release` reads the draft back by
name, size and digest (downloading and hashing the asset if GitHub reports no
digest):

| What the draft holds | Result |
|---|---|
| The complete, identical file | Adopted; not uploaded again. |
| This attempt's incomplete upload (state `starter` or `open`), before the seal | Deleted and uploaded once. |
| Duplicate names, another size or digest, or a missing or unrecognised asset state | `upload-conflict`; nothing is adopted or deleted. |
| An incomplete or missing asset after the seal was recorded | `seal-mismatch`; sealed bytes are never repaired. |

Publishing and public verification also require the release to be on this
attempt's tag, to carry its ownership marker, and to hold exactly the sealed
assets (unique names, identifiers and sizes, all completely uploaded, no
differing digest). Otherwise they stop `seal-mismatch` without writing an asset
or a receipt: inspect the release, and publish a new version.

The 900 s deadline is a ceiling, not a time budget. One stalled upload can by
itself use a third of the 45-minute normal-path target. No upload of the real
asset sizes (the macOS executable that exceeded the old deadline was
129,835,392 bytes) has yet been timed under this policy.

### Cleanup ownership

Resume removes only what an interrupted check recorded as its own. For Apple and
Docker these are the reserved image names, the containers linked to them or to
the run's owner label, and the private allocation. For SBX they are the sandbox
names the check claimed (each claimed only after it was seen to be absent) and,
on Linux, the remote directory whose owner file names this check. Nothing is pruned, and Apple and Docker never claim an
object that existed before the run. If absence cannot be verified, the ownership
record is kept and nothing is discarded: repair the host or service and run the
same command again.
`SUPERSEDE=1` and `make release-abandon` perform the same cleanup before they
move or delete state, so they also need the affected host reachable.

An attempt pinned by release tooling that predates the Apple, Docker and SBX
checks is not carried over: its pinned plan is rejected with `manifest-stale`,
including by this tooling's supersede and abandon. Abandon it from a checkout of
the tooling that created it, then start again.

### Repairing a blocked check

A native check blocked while running is reported as `native-blocked` with the
cause in brackets or in its logs; an SBX smoke as `sbx-smoke-blocked` with the
reason code. Preflight reports the service codes directly. Repair the named
prerequisite, confirm with `make release-doctor` (add `EXERCISE=1` for the bounded operations; a default inspection leaves them `NOT EXERCISED`), then run the same `make release` command.

| Reported cause | Repair |
|---|---|
| `apple-service-unavailable` | Install Apple Containers if `container` is missing; run `container system start` until `container system status` succeeds. |
| `docker-daemon-unavailable` | On the Linux host install or start Docker, give the SSH account access to the socket (for example through the `docker` group, then a new login) and check `ssh user@host docker version`. If the engine is not on the default socket, set `DOCKER_HOST` for noninteractive SSH sessions. |
| `sbx-cli-missing`, `sbx-cli-too-old` | Install or upgrade `sbx` to 0.54.0 or newer on the named host's `PATH` (over SSH, the noninteractive `PATH`). |
| `sbx-not-signed-in` | Run `sbx login` on the named host as that account; `sbx --no-input ls --json` must succeed. |
| `sbx-name-occupied` | A sandbox or remote directory with a name the check needs already exists. It is refused and left untouched; inspect it before removing it yourself. |
| `linux-host-unreachable`, `linux-host-prerequisite` | Restore noninteractive SSH, install the named tool (Git 2.32 or newer for the SBX smoke) or make the account's Docker configuration readable; the host must be Linux x86_64. |
| `sbx-builder-unavailable` | On the Linux host install or start Docker with Buildx for the SSH account; the message names which of the CLI, the server or Buildx is missing. |
| `sbx-oci-export-unsupported` | The named builder (with its driver) cannot export an OCI image, or the export exercise failed or timed out. On the Linux host provide an OCI-capable builder selected for the SSH account, or enable Docker Engine's containerd image store; the choice is yours and the release makes neither change. Confirm with `make release-doctor LINUX_HOST=user@host EXERCISE=1` (default inspection does not prove export). |
| `sbx-builder-storage` | The account's `sbx-kit-builder` store is read-only or failing. If the [repair conditions](#builder-repair) hold, `EXERCISE=1 REPAIR=1` (or the next `make release`) stops and restarts only that builder once; otherwise the stop prints the remedy: with no other `sbx` work running for the account, run `sbx --no-input stop sbx-kit-builder` yourself, then run the same command. |
| `sbx-builder-busy` | A build is using the builder, or another repair holds `builder-repair.lock`. Wait for it to finish, then run the same command. |
| `preflight-cleanup-unverified` (FAILED) | An exercise could not prove its cleanup. Inspect the retained intent in the state root's `preflight/` directory and remove only the resources it names. |
| `BLOCKED[tempdir]` | `AWMAN_TEST_TMPROOT` is unusable; the message gives the reason. Unset it or give a short absolute writable directory. |
| `network` during an upload | Check connectivity and run the same command; the draft is read back before anything is sent again. |
| `upload-conflict` | Inspect the draft. A completed, foreign, duplicate or unrecognised-state asset is never replaced by the release. |
| `seal-mismatch` | The sealed release changed: an asset is missing, extra, incomplete or different, the release was moved to another tag, or its ownership marker was removed. Do not publish it; choose a new version. |
| `sbx-selection-changed` | Run the command in the recovery line: the attempt's original `LINUX_HOST` selection, or `SUPERSEDE=1` before the seal to change it. |
| a `fixture-ownership` message in the native `runner.log` | Names reserved for the run were already present, or the reservation did not match. Inspect the runtime before retrying. |

A FAILED check is not repaired by rerunning. This includes the Linux reasons
`global-docker-config-changed` and `worker-cleanup-unverified`. Inspect its evidence, fix the
cause, commit and use `SUPERSEDE=1`. After a cleanup failure, check the named
host (`sbx ls`, `docker ps --all`, `container list --all`) for objects with the
names the evidence records (`awman-release-…` sandboxes, `awsmoke-…` images)
and remove only those.

If a second clone or machine holds the attempt (`attempt-locked`,
`state-foreign`), stop the other owner and run `make release TAKEOVER=<owner-id>`
using the id the message names. Operator-side release code can be repaired from
another checkout and resumed because the state refers to R by commit; bugs in
`release.yml` or the native kit are part of R and need a new commit.

Evidence is valid for 14 days (the plan may lower it). Every required item
must carry its completion time; expired or age-unknown evidence stops with
`evidence-expired` before sealing, landing, tagging and publication, including
a publication still pending after the tag exists. Before the seal, revalidate
with `SUPERSEDE=1`; once sealed or tagged, publish a new version. Only the
read-only verification of an already published release ignores expiry.

The publication-policy check fetches the current `main` into the controller
clone and compares the policy at exactly that commit, again after landing (a
server-side merge may absorb a concurrent policy change). A fetch failure is
infrastructure (`network`), not a policy verdict.

## Status, abandon and doctor

```sh
make release-status VERSION=vX.Y.Z    # read-only: phase table, first error and recovery, advisory CI
make release-doctor [LINUX_HOST=...]  # read-only inspection; EXERCISE=1 [REPAIR=1] for owned operations
make release-abandon VERSION=vX.Y.Z   # delete this attempt's own draft, claim and state
```

`release-status` shows each phase, the first error with its recovery, each
native and selected SBX outcome with its host and reason, a line when Linux SBX
was not selected, the SBX limits sentence, and the age and result of the latest
`main` and nightly gates. An Apple, Docker or SBX check with no result yet,
including one not started or still running, is also listed as BLOCKED; read the
first error and its logs before repairing a service. A published release without a
receipt is reported as published but unverified. It keeps separate sections for
exact-release CI, candidate results, unfinished native staging (stage, host,
allocation, bytes, cache use), and environment readiness (cached observation and
expiry, the original repair error and result, the explicit recovery command),
and a timing summary over the whole state-root lineage, so a current COMPLETE
never hides older gaps. Readiness is not candidate evidence and is shown as
such. `release-abandon` is refused
once the tag exists and never deletes a draft or claim it does not own. It
deletes the attempt's timing ledger with the rest of its state, so
[copy it first](release-measurements.md#collecting-real-samples) if the attempt
is a timing sample.

`release-status` also shows the controller invocation count and time, and ends
with one timing line and the command for the full report:

| Timing line begins | Meaning |
|---|---|
| `timing: COMPLETE` | A verified release with a complete breakdown; the line adds the minutes from decision to verification when a valid decision was recorded |
| `timing: <OUTCOME>; not a complete success sample` | The trace is complete but the outcome, such as a prepublication rehearsal or a stopped attempt, is not a verified release |
| `timing: INCOMPLETE (…)` | Required records are missing or unclosed, with up to three reason codes shown |
| `timing: INVALID (…)` | Records contradict each other, for example `clock-skew` or `decision-changed` |
| `timing: UNMEASURED` | No timing ledger was recorded |

`COMPLETE` does not by itself make a sample count towards p50 or p95; see
[eligibility](release-measurements.md#completeness-and-eligibility).

Private attempt state lives under `$AWMAN_RELEASE_STATE`, or
`$(git rev-parse --git-common-dir)/awman-release/`. It is private to the clone,
survives `cargo clean`, and holds the journal, exact plan bytes, verified
downloads, native results, SBX evidence, release evidence and the timing records.
A lost state directory recovers the SBX selection from the remote claim and,
once sealed, the native and SBX records from the sealed evidence. Lost timing
history is not recovered: the measurement is marked incomplete. The journal is a cache,
never proof; the remote claim and the seal are the authority. The remote claim
is the branch `awman-release-state/<version>`, kept as an audit record after
publication.

## Release timing

Every `make release` invocation, including refused, failed, blocked and
interrupted ones, is recorded in a private timing ledger, from before the
repository is resolved (the provisional ledger path is printed first), and
admission, each exercised check and any repair are intervals in it. `release-doctor`,
`release-status` and the report itself are not recorded. `release-decide` records
only its preparation interval. The ledger is a
measurement record only: it never authorizes publication, changes recovery or
substitutes for release evidence, and it is not uploaded with the release.

| Under the private state root | Contents |
|---|---|
| `<attempt>/timings.jsonl` | The attempt's events: phases, hosted jobs and steps, artifact transfers, real-host checks and waits, seal steps, confirmation, publication, verification and the receipt |
| `<attempt>/timing-health.json` | Whether any record was lost |
| `<attempt>/timing-context.json` | The operator's declared environment and cold/warm condition, as read at admission |
| `<attempt>/evidence/hosted/`, `<attempt>/evidence/timing/` | Retained timing sources: GitHub job records and imported traces |
| `timing-invocations/<id>/` | Each invocation's records from before it is attached to an attempt, including refused admissions |
| `superseded-<version>-…/` | The ledger of an attempt replaced by `SUPERSEDE=1` |

`<attempt>` is `vX.Y.Z`, `rehearsal-vX.Y.Z` or `disposable-vX.Y.Z`.

To measure a release, pass `DECIDED_AT` and, before starting it, declare its
conditions in a JSON file named by the clone's local Git config:

```sh
git config --local awman.release.timingContext /absolute/path/context.json
```

The [file format and the sampling procedure](release-measurements.md#collecting-real-samples)
are in the measurements document. Without a declared context the release is
unaffected, but its condition is `unknown` and it cannot count towards a
percentile.

### Timing report

```sh
make release-timings                                    # this clone's state root
make release-timings LEDGER=/absolute/path              # a state root, attempt directory or JSONL file
make release-timings LEDGER='/path with spaces' JSON=1  # JSON; add -s to make when redirecting
cargo xtask release timings --ledger /first --ledger /second [--json]
```

The report is read-only and needs no GitHub access. Without a path it reads the
clone's state root, so outside a Git checkout pass one. A directory is searched
for timing ledgers, including superseded and per-invocation ones, without
following symlinks.

The text output shows, per sample, its cohort, SBX selection, condition, outcome,
completeness with reasons, the main durations and the critical path with each
segment's source; then each cohort's sample count, percentiles, failures and
target verdicts. Samples are marked `REAL-MEASURED` only when they qualify for a
percentile, otherwise `SOURCE-OBSERVED` or `MODELLED`. With fewer than 10
qualifying samples p50 and p95 are blank and `UNMEASURED`. Selection rollups,
which acceptance is judged on, and the detailed component timings are in the JSON
output only. JSON includes local file paths.

A Mac-only attempt has five real-host checks and a Linux-selected attempt six,
with the Linux SBX smoke, its Docker dependency wait and (before dispatch) its
export exercise on the Linux host's timeline. They are different selections and
are never pooled into one cohort. Samples recorded under an earlier requirement
set or inventory, including Linux-selected samples from before the selection
was restored and Mac-only samples from while it was removed, keep their recorded
requirement set and are reported as historical; they are never relabelled as
measurements of the current policy.

For each sample the text report also names the version, commit and generation,
the SBX obligations (not their destinations: use `make release-status`), the
stops in order, invocation, attempt and retry counts, admission with the Linux
export exercise inside it, hosted queue/build/download/CI, host checks and each
check, seal/upload, publish/anonymous verification, pauses, recovery, the time
to the last stop, and whether this one release met the under-60-minute and
45-minute normal-path targets. Phase groups are the union of their intervals and
overlap one another: never add them. `unknown` means unavailable, not zero.
Per-job queue and run times and artifact transfers are in
`samples[].components` of the JSON output. The report required after a release
is described in [AGENTS.md](../../AGENTS.md#release-reliability-and-timing).

Exit 0 means a report was produced, whatever it says, including `MISS` and
`UNMEASURED`. Exit 2 means bad arguments, no readable input or an output failure.
A ledger written before the current format still loads, as a historical,
incomplete record. Definitions and acceptance rules are in
[release-measurements.md](release-measurements.md).

## Rehearsal

```sh
make release-rehearse [REPEAT=N]   # layer 1: no network
make release REHEARSE=1            # layer 2: real GitHub and hosts, no publication
```

`release-rehearse` drives the production state machine against a directory
standing in for GitHub and scripted hosts, injecting one fault at a time:
unreachable host, killed command, transient and product CI failures, lost
responses, partial uploads, moved `main`, tag and verify retries, a second
owner and incomplete evidence, plus Apple, Docker and SBX cases such as blocked,
failed, timed-out, interrupted, tampered, short or stale results, selection
changes and a changed SBX CLI, an upload that times out (alone or followed by a
lost response) and a controller-only repair that reuses verified evidence.
`cargo xtask release rehearse --list` names the registry. Each scenario asserts one primary error, one
recovery, what was not repeated and the final published state. Reports are
written to `target/release-rehearsal/`. Its latencies are modelled; they are
behavioral evidence, not wall-clock evidence.

`make release REHEARSE=1` runs from any branch against real GitHub, both real
hosts and their Apple Containers, Docker and SBX services. The
[selection rules](#sbx-host-selection) are the same as for a release: pass
`LINUX_HOST` on every invocation of a Linux-selected rehearsal, and leave it
unset (with a saved host) for a Mac-only one. A finished rehearsal keeps its local
state; remove it with `make release-abandon VERSION=vX.Y.Z REHEARSE=1`, after
copying any evidence and timing ledger you want, before starting the next one.
Rerunning an abandoned rehearsal on the same commit and version adopts its
earlier hosted runs; use a new commit when the builds must run again, as a timing
sample requires. It pushes to a `rehearsal/<nonce>` branch, uses a separate claim,
builds a draft, then stops before landing and deletes its draft. It can never
land, tag or publish (`rehearsal-refused`). It needs `release.yml` and the
current `ci.yml` on the default branch. It measures prepublication work only.

```sh
git config --local awman.release.rehearsalRepos <owner/repo>   # explicit authorization
make release REHEARSAL_REPO=<owner/repo> LINUX_HOST=user@host   # complete rehearsal
```

`REHEARSAL_REPO` runs the complete production path (land, tag, publish,
anonymous verification) from a clone whose `origin` is a **disposable**
repository holding a copy of the source and the one-time workflow rollout. It
is refused for the canonical repository, for a repository not listed in the
clone's `awman.release.rehearsalRepos`, and when `origin` differs. Its tag and
release are named `rehearsal-vX.Y.Z-<nonce>`, never a product version; its state
is `disposable-vX.Y.Z` and `make release-status VERSION=vX.Y.Z
REHEARSAL_REPO=<owner/repo>` reads it. Preparing the disposable repository is
environment setup; its policy, runner capacity and network differ from
production and must be disclosed with any measurement. Running it is a remote
write and needs a maintainer's explicit authorization. See
[release-measurements.md](release-measurements.md).

## Residual risks

Release is deliberately narrower than the broad gates. The following can reach
a release without blocking it:

- A macOS or Windows host-code regression, lint, licence or advisory finding,
  web, musl and dependency or helper-scan result in changes that never ran the
  broad `pr`/`main` gate. Those run on pull requests and `main` and nightly, and
  are shown as advisory lines at confirmation.
- The release CI gate runs only `component-security`, `component-parity-builtin`,
  `boundary-offline` and `xtask-release-contract` on Linux x86_64 default. The
  remaining Linux unit, component, boundary and xtask suites, including the
  builtin unit archive, run in `pr`, `main` and `nightly`; they are advisory for
  unmerged release source. A regression found there may require a later fix.
- Per-agent guest breadth, builder/strategy, soak, Docker, registry and Git
  boundaries, and Linux replacement and extended persisted-state upgrade
  coverage run only in the operator-run native diagnostic (`make validate-native`
  on the host being diagnosed) and have no schedule. The release Apple
  Containers and Docker smokes cover one synthetic session each, not those
  boundary suites.
- SBX provider, policy and credential coverage is opt-in through `boundary-sbx`
  or `artifact-sbx-smoke`. Provisioned nightly SBX runs are diagnostic. The
  release SBX smoke does not claim provider or effective-policy coverage on
  either host.
- Apple, Docker and SBX results describe the service versions the hosts ran. A
  Docker or Apple Containers service or CLI change after a passed result does not
  rerun it; the recorded CLI path, digest and version are shown in the
  confirmation and status output. `SUPERSEDE=1` before the seal starts a new
  attempt. A changed `sbx` CLI reopens its check before the seal.
- Reproducibility of the shipped bytes is observed only for Linux x64 default in
  the nightly; the four shipping target/feature combinations are not covered by
  a reproduction check.
- A historical Linux builtin upgrade is not claimed: no Linux predecessor
  exists, and a missing predecessor is blocked evidence, never a pass.
- The post-landing `main` gate does not prove R; the release gate does.
- Native results are produced on operator machines and are not Actions
  attestations; build provenance of every asset is. This matches the existing
  trust root: the operator's login already tags and publishes.
- Experimental SBX provider and policy breadth is opt-in and does not block release. The shipping runtime retains its unsupported-agent, option, host and sandbox-reuse refusals.
- The Linux host, Apple Containers, Docker and the SBX logins are required
  dependencies. An unavailable one retains valid work and publication waits.

Not weakened: no host agent execution, no credential sent to the Linux host, no
self-hosted runner, and the tag exists only at the commit every attestation
names.

## Verifying a published release

Anyone can verify an asset with
`gh attestation verify <file> --repo prettysmartdev/awman --signer-workflow prettysmartdev/awman/.github/workflows/release.yml`
and compare it with the release's `SHA256SUMS`; see
[docs/11-runtimes.md](../../docs/11-runtimes.md).

