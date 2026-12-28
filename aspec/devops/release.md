# Release operator runbook

A release is one command run from the Apple Silicon release Mac:

```sh
make release                        # Linux host from the saved Git value
make release LINUX_HOST=user@host   # Linux host named on this invocation
```

It starts the hosted CI gate, the four asset builds and the build of the default
agent images together, runs the four required native checks on exact attested
bytes (two on this Mac, two on the Linux host), seals one draft release, asks
once for confirmation, then lands the release commit on `main`, tags it, tags
the images, publishes the draft and verifies the public bytes and images
anonymously. The inventory is the same for every attempt:
`LINUX_HOST` and the saved value only name the Linux destination, and neither
adds or removes a check. After any stop, the recovery is the same command
again, with the same `LINUX_HOST` and `DECIDED_AT` if the attempt was started
with them (the recovery line of the output names anything else it needs):
completed work is kept and only unfinished work is repeated.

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
- Every image that `ci/agent-images.toml` publishes is built once at R for
  `linux/amd64` and `linux/arm64`, tested on both, pushed **by digest without a
  tag**, attested and sealed. Only after the Git tag exists does its
  `vX.Y.Z` tag point at the sealed digest. See
  [Default agent images](#default-agent-images).
- Exactly four checks run on real hosts, all required, with no waiver flag and
  no selection: the signed offline boot plus persisted-state upgrade of the
  macOS asset and the Apple Containers smoke on the Mac, and the offline KVM
  boot and the Docker smoke of the Linux amd64 asset on the Linux host. A
  missing, blocked, short, timed-out, stale, unbound or failed result prevents
  sealing. A blocked check never falls back to another runtime or another host,
  and a later invocation never drops or adds a check.
- Publication evidence is **sealed** before confirmation: `SHA256SUMS`,
  `release-evidence.json` and `seal.json` freeze every asset digest, every image
  digest, the CI run, the native results, the commit, tree and plan. The confirmation, the tag
  message and the published release all name the same seal digest.
- R is validated first and landed unchanged: fast-forward when `main` has not
  moved, otherwise a server-side merge commit. There is no squash, so the tag
  points at exactly the commit whose bytes were built and booted. Unrelated
  movement of `main` is tolerated; a merge conflict or a change to the
  publication policy blocks with a named reason.
- A published tag, published assets and the `vX.Y.Z` tag of an image are never
  moved, replaced or deleted. A
  bad release is superseded by a new version.
- Nothing runs an agent on a host. The boot, Apple Containers and Docker checks
  run a synthetic agent only inside a guest or container started by the exact
  asset; every host mount lies in the check's private state and no parent of the
  private test repository is mounted. No GitHub token or provider key is sent to the Linux host. No
  self-hosted runner executes repository workflows.

## Prerequisites (the prepared environment)

`make release-doctor` checks the prerequisites below for the current commit
without starting a release. **Its default is read-only inspection.** It creates no container, claim,
journal, lock, remote branch or ledger, and every operation row reports
`NOT EXERCISED`: an inspection reads facts and must not read as readiness.
There are two explicit [doctor modes](#doctor-modes-and-probes) (inspect and
`EXERCISE=1`). `make release` runs the shared *exercised* admission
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
- `origin` is the canonical repository. `release.yml`, `images.yml`,
  `images-tag.yml` and the current `ci.yml` are active on the default branch.
  This is one-time rollout work, not a per-release step.
- Every image package exists on `ghcr.io`, is public and has at least one tagged
  version ([one-time setup](#one-time-package-setup)). Preflight reads each one
  without a login (`github.image-packages`) and stops with
  `image-package-unavailable` otherwise.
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
- A Docker Engine and `python3` are not used on the Mac.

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

The Linux destination is the explicit `LINUX_HOST` (the Make variable, an
exported environment variable or `--linux-host`, nonempty) when one is given,
otherwise the value saved in `git config --local awman.release.linuxHost`,
which is written after the first successful preflight. Both name the same two
checks, `native.linux-x64` and `native.linux-x64-docker`, so the source of the
value never changes the obligations. The destination is frozen when the
attempt is pinned: see [Linux host and resume](#linux-host-and-resume).

Run the release with no Git routing variables (`GIT_DIR`, `GIT_WORK_TREE` and
the like) set on the Mac.

### Doctor modes and probes

These inspections run in every mode, are read-only and report `inspected`:

| Probe | What is checked | Bound | Stop code |
|---|---|---|---|
| Mac boot host | Hypervisor.framework, tools, socket path, 4096 MB free, pinned downloads | | `mac-host` |
| Apple Containers | `container system status` | 20 s | `apple-service-unavailable` |
| Linux boot host | architecture, `/dev/kvm`, tools, seccomp, free disk | SSH connect 8 s | `linux-host-unreachable`, `linux-host-prerequisite` |
| Linux Docker | architecture, tools, free disk, `docker version` reaching a server | 20 s | `docker-daemon-unavailable`, or the Linux host codes |

A host taken from `awman.release.linuxHost` gets the same probes as one given
explicitly. One failing boundary is reported, the first in this order:
reachability, operating system and architecture, tools, Docker.

#### Doctor modes

```sh
make release-doctor [VERSION=...] [LINUX_HOST=...]                       # inspect
make release-doctor [VERSION=...] [LINUX_HOST=...] EXERCISE=1            # exercise
```

| Mode | Does | Report labels |
|---|---|---|
| default (inspect) | The read-only inspections above, plus the source-checkout and pinned-fixture diagnostics, which only use private scratch. No service allocation or archive build. | `inspected`; every operation `NOT EXERCISED` |
| `EXERCISE=1` | Also the bounded minimal operations of the selected, unfinished obligations ([below](#exercised-versus-inspected-readiness)), each with owned resources and independently verified cleanup. Refreshes the readiness cache, never reads it. | `exercised`, with budgets, cleanup status and proof limits |

`REPAIR=1` is refused by `make` and the release CLI (exit 2) before any state
is touched. Doctor also rejects the release-only flags (`SUPERSEDE`, `TAKEOVER`,
`YES`, `DECIDED_AT`, `REHEARSAL_REPO`). Doctor never takes an attempt claim,
journal, publication lock or timing ledger, and never pushes, dispatches or
publishes. Each completed check is persisted atomically as a versioned JSON
report under the state root's `preflight/reports/` (check ID, host and account,
endpoint and CLI identity where known, mode, budgets, timestamps, outcome and
original error, owned PIDs, cleanup status and proof limits); older
reports are kept and diagnostic text is filtered. An exercised run holds one
diagnostic lock so two doctors cannot overwrite each other; inspection holds
none.

#### Exercised versus inspected readiness

An **inspection** reads facts: the CLI is present, the service answers, the
login lists. An **exercise** performs the smallest real operation a check will
need and proves only that operation. Neither is release evidence: nothing in
native, seal or publication reads a doctor report or the readiness
cache, no readiness record converts into a native result, and a staged
byte is never an attested one.

| Exercise (operation / cleanup budget) | Proves | Does not prove |
|---|---|---|
| `mac.apple.lifecycle` (120 s / 120 s) | An owned image tag, container create, start, exec and exact-resource removal succeed, read back by independent inventory | The candidate's session; the service still running later |
| `linux.kvm.access` (60 s / 60 s) | Private allocation, read/write `/dev/kvm`, a 1 MiB write and digest readback, the cached pinned predecessor's digest, execute bit and `--version` | That a VM boots |
| `source.fixture-configs` (420 s, only `EXERCISE=1` in doctor) | The registered production-resolver regression, run in private scratch; a zero-test success is rejected | Hosted exact-asset fixtures, which stay required |

A required environment exercise that lacks a reviewed diagnostic input is
BLOCKED before dispatch, including in explicit doctor exercise mode. Read-only
doctor still labels the operation NOT EXERCISED. Subprocesses are owned: creation is recorded before the process
starts, each owns its process group, deadlines and cancellation kill and reap
it, and cleanup runs under its own budget even after cancellation. A retained,
unreconciled intent is reconciled before any new resource is allocated; cleanup
that cannot be verified stays FAILED (`preflight-cleanup-unverified`) with
ownership kept.

#### Readiness cache

Only `make release` admission *reads* `<state root>/readiness-cache.json`
(private, 0600); `EXERCISE=1` refreshes it. A hit needs an exactly equal key and
`observed <= now < observed + TTL`. Login, identity, tools, service, free space,
GitHub and source are never cached, and the identity row that
binds a key must itself pass live in the same invocation.

| Cached check | TTL | Bound to |
|---|---|---|
| `mac.apple.lifecycle` | 30 min, **disabled until host/account/service identity is available** | Apple CLI digest and version, endpoint, host, account, service instance and fixture digest. Software version alone cannot identify a service |
| `linux.kvm.access` | 60 min | live boot ID and account, predecessor digest |

The key also names the host, endpoint, driver fingerprint and the served
obligation IDs. Only passed, exercised records with
verified cleanup are stored. A failed check or unverified cleanup drops that
host's entries, a runtime failure in a native check (including a worker error without a
result report) invalidates them,
and a retained unreconciled intent forces a live run. A cached row is labelled
as cached with its observation and expiry time; it does not prove the service is
running now, or anything about the candidate.

Cache updates use a nonblocking local file lock. Unwritable state or contention
falls back to live exercises. If a failure cannot invalidate the cache exclusively,
a private `readiness-cache.disabled` marker disables optional reuse; subsequent
releases continue with live checks. Invalid or overflowing expiry values are
cache misses. None of this state can satisfy a candidate check.

#### Admission scope

`make release` runs one shared exercised admission for the *unfinished*
obligations of the attempt. A host whose checks have all finished is
not touched, and publication or verification of sealed checks needs no finished
native host. Source, version and ref admission comes first and is unchanged; the
exercised admission completes before a new claim, source push or dispatch, and
its report digest is kept in the journal. Command bounds are unchanged (tools
and services 20 s, GitHub and the anonymous image package reads 120 s each, host supervisor 60 s, SSH connect 8 s, pinned
download 900 s per input) and the exercise budgets are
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

All of them are in addition to the hosted `release` gate and the hosted
exact-byte smoke of all four assets. The declarations live in `ci/gates.toml`
(`[release.native.*]`); the manifest policy requires exactly these four ids,
with these hosts and assets, and rejects any other check, host, asset or step
list. The inventory is the same for every attempt. There is no waiver, and
each check contributes to the seal and to the release timing.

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

### Linux host and resume

The Linux host for `native.linux-x64` and `native.linux-x64-docker` is the
explicit `LINUX_HOST` if one is given (the Make variable, an exported
environment variable, or `--linux-host h`, nonempty), otherwise the saved
`awman.release.linuxHost`. Where the value came from never changes the
obligations: both spellings select the same four checks. The destination is
frozen in the journal, the remote claim and the sealed evidence when the attempt
is pinned.

| Resume input | Behaviour |
|---|---|
| the same destination, given or saved | Continues; only verified evidence is reused. |
| no `LINUX_HOST` | Continues on the frozen destination. |
| a different destination | Stops `linux-host-changed`, including after results have passed. Restore the frozen destination, or use `SUPERSEDE=1` before sealing to start a new attempt on another host. |

A sealed or tagged attempt cannot be superseded and its destination cannot
change. An attempt keeps the plan it pinned; upgrading the controller never
widens or narrows it. A pinned plan that this tooling cannot validate against
the current manifest stops `manifest-stale`.

### Legacy attempts

Attempts pinned by earlier tooling (release plan, journal, remote claim and
evidence schema 1, which carried Docker Sandboxes checks) are historical.
Current tooling reads them as inert data: it never executes, repairs or
completes one, and never rewrites its bytes.

| Retained state | Behaviour |
|---|---|
| Unsealed, nothing owned | Refused with `legacy-unsealed`. `SUPERSEDE=1`, with the original `DECIDED_AT`, archives the original plan, journal, logs, ledger and results and starts a new attempt that must pass the current contract. |
| Unfinished ownership of a retired resource | `legacy-ownership`: both supersede and abandon stop. Reconcile with the original pinned tooling, which checks its smoke results, recovery sweeps, provider intents and leases, and repair records. A resolved legacy abandon archives before deleting. |
| Sealed, tagged or published | `legacy-read-only`: status only. Finish or reverify it with the original pinned tooling, or choose a new version. |
| Lost local journal | The remote claim is read, the boundary and decision kept, and the same refusals apply. |
| Unknown schema, corrupt or incompatible bytes, retired fields in a current document, an invalid marker or archive, a changed claim parent | Rejected; nothing replaces the retained state. |

Legacy ledgers stay readable by the [timing report](#timing-report) under
their original requirements and are never pooled with current samples.

### Scheduling and deadlines

Each check starts once its asset (and, for a native check, its kit) is
verified, while hosted work continues. The controller runs at most two of these
checks at once per host. Different hosts run in parallel, so the KVM boot and
the Docker smoke share the Linux host while the two Mac checks share the Mac.

| Check | Deadlines |
|---|---|
| Apple and Docker smoke | test suite 420 s, kit run 480 s, controller 780 s; kit service commands 20 s each; owned-object cleanup 120 s |
| Other admission exercises | Apple lifecycle 120 s / 120 s; KVM access 60 s / 60 s; doctor-only source fixture 420 s (see [exercised readiness](#exercised-versus-inspected-readiness)) |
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
is FAILED. A preflight probe, or an SSH stage or
upload that cannot reach the host, is BLOCKED, as is a lost SSH connection.
Cleanup steps keep their own deadline after the overall deadline or an
interrupt. Commands the controller and kit bound are killed with their process
groups.

When SSH loses a Linux check's response after the remote worker was
dispatched, any receipt that did arrive is read first, and a product failure
recorded there stays FAILED. Otherwise the controller reconciles independently:
only if it proves the worker stopped and its claimed objects and remote
directory absent is the check BLOCKED `linux-host-unreachable` and run again by
the same command. A host that is still unreachable stays BLOCKED with the
ownership record kept. Cleanup that cannot be verified is FAILED.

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
- The seal requires a passed record for each of the four native checks,
  re-verifies their raw files and applies the evidence age limit to each.
  `release-evidence.json`, covered by the seal digest, carries the native
  records (with `service`), the Linux destination and one gate line per check.
  Raw directories stay in private state. The release plan, journal, remote
  claim and `release-evidence.json` use schema 2; the claim carries the exact
  plan bytes and, once sealed, the bound seal.

## The command

```sh
make release [VERSION=vX.Y.Z] [LINUX_HOST=user@host] [YES=1] \
             [SUPERSEDE=1] [TAKEOVER=<owner-id>] [REHEARSE=1] \
             [DECIDED_AT=<RFC 3339 time>] [REHEARSAL_REPO=<owner/repo>] \
             [WITHOUT_IMAGES=<image>,...]
```

`WITHOUT_IMAGES` is for one case only: an image that failed in this attempt; see
[Releasing without an image](#releasing-without-an-image).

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
| preflight | Admit the checkout (branch, clean, version, notes, no existing Git tag, release or image version tag, base ancestry), then the shared [exercised admission](#admission-scope) of the unfinished obligations: tools, GitHub capabilities, workflows, the public image packages, both hosts, Apple Containers, Docker, pins and the minimal exercises (Apple lifecycle and KVM access). Cached readiness may serve a still-valid exercise. |
| pin | Pin R, its tree, the release plan bytes, policy digest and Linux destination, then create the remote ownership claim. |
| push | Push R to `release/vX.Y.Z`, never forced. |
| dispatch | Start the CI `release` gate (or reuse authenticated passing evidence for exactly R), the four asset builds and one `images.yml` run at R, each with a durable idempotency key. |
| collect | Verify CI evidence; per asset verify the attested bytes, the build record and the native kit; per image verify the attested record, then read the pushed digest without a login and verify its attestation with the operator's `gh` login. One automatic rerun of a classified infrastructure failure per item: a lost runner, or a failed step that the workflow at R defines as transport (checkout, toolchain setup, artifact upload/download, attestation, and for images the builder setup, the download of the SBOM tool, the registry login and the push by digest); any other failed step is a product failure. In the image run, a job that needs a failed job is not judged: it fails because of the first one. Native checks start as soon as their inputs verify. |
| native | Finish the four native checks and verify their raw results. |
| seal | Re-authenticate the retained hosted evidence (verified CI record, every `build.json` and asset digest, every image record; missing files are recovered from the pinned run and artifact IDs, never rebuilt), and the native results, then create or adopt the owned draft, upload and reconcile the assets, write the seal. |
| confirm | Require a passed [dry run](#default-agent-images) of `images-tag.yml` on this seal, then print the summary and ask for `y`. `YES=1` answers it. |
| land | Fast-forward or server-side merge R into `main`. |
| tag | Create the annotated tag `vX.Y.Z` at R carrying the seal digest, then dispatch `images-tag.yml` at that tag, which points each image's `vX.Y.Z` tag at its sealed digest, and read every tag back anonymously. |
| publish | Turn the draft into the latest release. |
| verify | Download every asset anonymously, compare to the seal, `SHA256SUMS` and attestations; read every image's version tag anonymously, compare it to the seal and verify its attestation; write the receipt. |
| cleanup | Remove kits, the controller checkout and verification copies. |

### Default agent images

`ci/agent-images.toml` lists the images. The release handles all of them or
stops. The operator may then leave out a failed agent image by name; see
[Releasing without an image](#releasing-without-an-image).

1. *Build* (`dispatch`, `collect`): one `images.yml` run in `release` mode at R
   builds, tests, pushes by digest and attests every image. Its
   `image-record-<name>` artifact is evidence only after the release command has
   checked its identity, commit, version, mode, platforms and digests, and that
   `images.yml` at R attested it. Nothing is tagged.
2. *Seal*: `seal.json` lists each image (name, repository, index digest,
   per-platform digests, agent, agent version, whether it was pushed), and
   `release-evidence.json` keeps the records. The 14-day evidence limit applies.
3. *Dry run* (start of `confirm`): `images-tag.yml` at R with `dry_run` does
   everything except the tagging, on this seal: it reads `seal.json` from the
   release-state branch the command names (`state_branch`), compares its digest
   with the one the command sends (`seal_sha256`), logs in to the registry, and
   checks that every pushed digest is served and attested and that no version tag
   already names another digest. A tagging run ignores both inputs. There is no Git tag yet, so this is the last moment at which a
   broken tagging job costs nothing. A passed run is kept for that seal. A
   rehearsal runs it at the end of `seal`.
4. *Tag* (after the annotated Git tag, before the draft becomes public): one
   `images-tag.yml` run, dispatched at the Git tag so that a deleted release
   branch does not matter. It accepts only a dispatch at the release commit, a Git
   tag at that commit and a `seal.json` on the release-state branch whose digest
   is the one in the tag message, and tags only what that seal lists. Every sealed
   digest must have a provenance attestation of `images.yml` for R before the
   first tag is written. A tag that
   already names the sealed digest is a no-op; one that names another digest is
   refused. The command waits up to 30 minutes, then reads every tag back
   without a login.
5. *Verify*: the receipt lists every image that was read back.

An attempt whose plan predates the images has no image obligation and keeps the
requirements it was created with.

No rehearsal, on the canonical or a disposable repository, pushes, tags or reads
the real packages: `images.yml` runs in `rehearse` mode, which builds, tests and
records the images only. The dry run of `images-tag.yml` then covers the build of
its tool, the seal on the state branch and the login, but no digest: the seal
says that no image was pushed.

#### Releasing without an image

A vendor's installer can be down for longer than a release can wait. After the
stop `image-build-failed` (or `build-infrastructure`, once the automatic rerun
has failed too) the operator may name the failed images:

```sh
make release VERSION=vX.Y.Z WITHOUT_IMAGES=awman-codex   # plus the other options of the recovery line
```

- The choice is always explicit. The stop message names the option, but the
  command it prints does not contain it, and `YES=1` alone never implies it.
- Only an agent image whose build, test or acceptance check failed in the finished
  image run of this attempt can be named. The command refuses
  (`without-images-refused`) a name that is not in the plan, `awman-base`, an
  image that passed, an image that was accepted and only could not be pushed or
  attested, a run that has not finished, and a sealed attempt.
- Every image that is missing must be named; otherwise nothing is left out.
- The choice belongs to one attempt. It is recorded in the journal and the claim
  as `images_left_out` (name, repository, reason, time), so a resume does not need
  the option again. A new attempt, `SUPERSEDE=1` included, starts with all
  images and refuses the option until its own image run has failed.
- The seal, `release-evidence.json` and the receipt carry the same list. The
  confirmation, `release-status` and the timing report name the image. A seal
  without the list has the same bytes as before the option existed.
- A recorded choice is not taken back within the attempt. To include the image
  after all, use `SUPERSEDE=1` before the seal. After it, answer `n` at the
  confirmation and [abandon](#status-abandon-and-doctor) the attempt.

The image follows when its installer works again:

```sh
make release-image VERSION=vX.Y.Z IMAGE=awman-codex
```

1. It requires a published release whose annotated Git tag matches the seal on
   the release-state branch, and a name in that seal's `images_left_out`.
   Everything else is `late-image-refused`.
2. It dispatches `images.yml` in `release` mode at the Git tag for this image
   only. Its base is built again in the same run and is not published.
3. It checks the record, the anonymous read of the digest and the attestation as
   a release does, then writes `late-image-<name>.json` to the release-state
   branch: name, repository, version, commit, index and platform digests, agent
   version and run. The file is written once; a different digest is refused.
4. It dispatches `images-tag.yml` at the Git tag with `late_image`. The job takes
   the digest from that file, only for a name that the seal left out, and only
   with an attestation of `images.yml` for the release commit. Then the command
   reads the tag back without a login.

After any stop, run the same command again. It finds its runs and the recorded
digest; a build is used again for 7 days while nothing is recorded. The
nightly comparison of release tags accepts a missing tag only for a name that the seal left
out, and compares a late tag with its file.

#### One-time package setup

Once per image, by a maintainer, after the workflows are on the default branch.
A newly listed agent needs the same before the next release.

1. Dispatch `images.yml` in `nightly` mode. The first push creates each package,
   private.
2. Make every package public (package settings, **Change visibility**). The
   organization must allow public packages.
3. Check that this repository has the **Admin** role under **Manage Actions
   access** of each package. Pushing needs only write; the nightly
   [clean-up](cicd.md#agent-image-workflows) deletes versions and needs Admin.

Preflight cannot tell a missing package from a private one, and does not prove
that the workflow may write to it.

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
landing mode, the four asset digests with attestation status, each image with its version tag, digest and agent version, CI evidence (reused
or new), each of the four native results with its host, the seal digest, the age and result of the latest `main` and nightly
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
the frozen `LINUX_HOST` destination and `REHEARSE=1` or `REHEARSAL_REPO` where they apply.

- A **transient** stop (host, network, runner, interrupt) is recovered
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
| An image build or its test failed | Nothing was tagged. If a service or a vendor's installer was down, re-run the failed jobs of the image run on GitHub, then run the same command: it picks up the new attempt. If the installer stays down, release [without that image](#releasing-without-an-image). If the recipe or its test is wrong, fix it, commit and use `SUPERSEDE=1`. |
| Stopped after `WITHOUT_IMAGES` was accepted | Nothing. The choice is recorded; the same command without the option continues. |
| `make release-image` stopped | Run it again. An unfinished run is awaited; a recorded image is not built again, only tagged. |
| The dry run of the tagging job failed | Nothing is public yet. The same command dispatches a new dry run. If the workflow itself is wrong, the sealed attempt cannot be superseded: [abandon](#status-abandon-and-doctor) it, fix the workflow and release from the new commit. |
| Stopped while tagging the images | An unfinished `images-tag.yml` run is awaited, not sent again. After a failed one, a new run writes only the missing tags. The draft stays private until all are correct. |
| Host unreachable or lost mid-check | Only that host's unfinished checks after the host is back; a passed result is reused. Cleanup authenticates and stops the recorded remote worker before removing its claimed resources. |
| A native check is BLOCKED | That check, once the prerequisite is repaired. Its earlier evidence directory is kept (suffix `-rejected-` or `-blocked-`). |
| Interrupted during an Apple or Docker smoke | A native run that is still alive or has finished is adopted; otherwise the check's recorded objects are removed and verified before it runs again. |
| SSH response lost during a Linux check | The worker and its objects are reconciled and verified absent first, then only that check runs again. A recorded product failure or unverifiable cleanup stays FAILED. |
| Ctrl-C or SIGTERM | The signal is acknowledged immediately (within about 25 ms of polling) with the persisted work, intents and deadlines it leaves; owned native workers drain within 10 s; hosted runs continue on GitHub and are named. Nothing completed is repeated; the recovery line gives the exact command. |
| Native upload held, slow or cancelled | Other results are still collected. An interrupted upload leaves its intent and no cache entry; resume re-stages the same allocation and reuses verified blobs. |
| Hosted runner never acquired | One automatic rerun of the failed jobs per item and generation; then BLOCKED naming the run (see [Scheduling and deadlines](#scheduling-and-deadlines)). |
| `SUPERSEDE=1` blocked before the new attempt was pinned | Keep `SUPERSEDE=1`, as the recovery line says, until the new attempt is pinned. It continues as the next generation; the archived attempt is not rebuilt. |
| `LINUX_HOST` changed against the frozen destination (`linux-host-changed`) | Nothing. Restore the frozen destination, or see [Linux host and resume](#linux-host-and-resume). |
| A schema 1 attempt from earlier tooling (`legacy-unsealed`, `legacy-ownership`, `legacy-read-only`) | Nothing. See [Legacy attempts](#legacy-attempts). |
| Upload timed out, interrupted or its response lost | Reads the draft back first; a complete, identical asset is adopted, and only an owned incomplete upload is deleted and sent again before the seal. See [Uploads](#uploads). |
| Tag created, publish failed | Publish only; the tag is untouched. |
| Published, verification failed on the network | Verification only. |
| Published, but an image is missing or private (`verify-unavailable`) | The message names the package. Make it public again, then run the same command. Evidence age and policy are no longer checked: nothing more is written. |
| `main` moved | Unrelated movement: fast-forward or merge. A conflict or publication-policy change stops with a single named blocker. |
| State directory lost | Rebuilt from the remote claim and seal; ownership is never invented. A sealed attempt recovers its evidence records and their original completion times from the sealed `release-evidence.json`, so their age is never reset. |
| Receipt, tag annotation or public assets lost after publication | Completed `tag`, `publish` and `verify` are re-probed: a bound receipt and the sealed public assets are required, otherwise read-only verification runs again or the command stops with the named defect. |

A **product failure** (`ci-failed`, `build-failed`, `native-failed`,
invalid evidence including `image-evidence-invalid`, `verify-mismatch`,
`image-tag-foreign`) is final for that
evidence: fix the cause, commit and run `make release SUPERSEDE=1` to start a new **unsealed** attempt at the new
commit. Rerunning until green is not a policy. A sealed or tagged identity
cannot be superseded; choose a new version. The one exception is
`image-build-failed`: vendors' installers are outside awman's control, so its
failed jobs may be re-run at the same commit, or the image may be left out.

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

Resume removes only what an interrupted check recorded as its own. These
are the reserved image names, the containers linked to them or to the run's
owner label, the private allocation and, on Linux, the remote directory whose
owner file names this check. Nothing is pruned, and the checks never claim an
object that existed before the run. If absence cannot be verified, the ownership
record is kept and nothing is discarded: repair the host or service and run the
same command again.
`SUPERSEDE=1` and `make release-abandon` perform the same cleanup before they
move or delete state, so they also need the affected host reachable.

An attempt pinned by release tooling that predates the Apple and Docker checks
is not carried over: its pinned plan is rejected with `manifest-stale`,
including by this tooling's supersede and abandon. Abandon it from a checkout of
the tooling that created it, then start again. Schema 1 attempts are covered by
[Legacy attempts](#legacy-attempts).

### Repairing a blocked check

A native check blocked while running is reported as `native-blocked` with the
cause in brackets or in its logs. Preflight reports the service codes directly. Repair the named
prerequisite, confirm with `make release-doctor` (add `EXERCISE=1` for the bounded operations; a default inspection leaves them `NOT EXERCISED`), then run the same `make release` command.

| Reported cause | Repair |
|---|---|
| `apple-service-unavailable` | Install Apple Containers if `container` is missing; run `container system start` until `container system status` succeeds. |
| `docker-daemon-unavailable` | On the Linux host install or start Docker, give the SSH account access to the socket (for example through the `docker` group, then a new login) and check `ssh user@host docker version`. If the engine is not on the default socket, set `DOCKER_HOST` for noninteractive SSH sessions. |
| `linux-host-unreachable`, `linux-host-prerequisite` | Restore noninteractive SSH, install the named tool or make the account's Docker configuration readable; the host must be Linux x86_64. |
| `preflight-cleanup-unverified` (FAILED) | An exercise could not prove its cleanup. Inspect the retained intent in the state root's `preflight/` directory and remove only the resources it names. |
| `BLOCKED[tempdir]` | `AWMAN_TEST_TMPROOT` is unusable; the message gives the reason. Unset it or give a short absolute writable directory. |
| `network` during an upload | Check connectivity and run the same command; the draft is read back before anything is sent again. |
| `upload-conflict` | Inspect the draft. A completed, foreign, duplicate or unrecognised-state asset is never replaced by the release. |
| `seal-mismatch` | The sealed release changed: an asset is missing, extra, incomplete or different, the release was moved to another tag, or its ownership marker was removed. Do not publish it; choose a new version. |
| `workflow-missing` | Merge the named workflow to the default branch. |
| `image-package-unavailable` | The message names each package and its settings page. Create and publish it as in the [one-time setup](#one-time-package-setup). |
| `image-build-failed` (FAILED) | A build, test or publishing step of the image run failed. Re-run its failed jobs on GitHub if the cause was outside awman; otherwise fix it and use `SUPERSEDE=1`. To release without the image for now, add `WITHOUT_IMAGES=<image>`. |
| `without-images-refused` | The message says why a name cannot be [left out](#releasing-without-an-image). Drop it and run the command again. |
| `late-image-refused` | `make release-image` was used for an image that the published release did not leave out, or another digest is already recorded. Nothing was tagged. |
| `late-image-build-failed` (FAILED) | The late image failed to build or test. Wait for the installer and run `make release-image` again. A recipe that must change needs a new version: the Git tag's source is fixed. |
| `late-image-tag-failed` | The tagging run of a late image failed. Inspect the named run, then run `make release-image` again. |
| `image-tag-check-failed` | The dry run of `images-tag.yml` failed or GitHub refused it. Inspect the named run; nothing irreversible has happened. |
| `image-tag-failed` | Some version tags are missing after the tagging run, or could not be read. Inspect the named `images-tag.yml` run and the package's Actions access, then run the same command. |
| `image-tag-foreign` (FAILED) | A version tag names a digest this release did not seal. It is never overwritten; find out who wrote it and choose a new version. |
| `image-evidence-invalid` (FAILED) | A record, digest or attestation of an image is missing or wrong. Before the seal, fix the cause and use `SUPERSEDE=1`; afterwards choose a new version. |
| `linux-host-changed` | Run the command in the recovery line with the attempt's original destination, or `SUPERSEDE=1` before the seal to change it. |
| a `fixture-ownership` message in the native `runner.log` | Names reserved for the run were already present, or the reservation did not match. Inspect the runtime before retrying. |

A FAILED check is not repaired by rerunning. This includes the Linux reasons
`global-docker-config-changed` and `worker-cleanup-unverified`. Inspect its evidence, fix the
cause, commit and use `SUPERSEDE=1`. After a cleanup failure, check the named
host (`docker ps --all`, `container list --all`) for objects with the
names the evidence records (`awsmoke-…` images)
and remove only those.

If a second clone or machine holds the attempt (`attempt-locked`,
`state-foreign`), stop the other owner and run `make release TAKEOVER=<owner-id>`
using the id the message names. Operator-side release code can be repaired from
another checkout and resumed because the state refers to R by commit; bugs in
`release.yml`, the image workflows or the native kit are part of R and need a new
commit.

Evidence is valid for 14 days (the plan may lower it). Every required item
must carry its completion time; expired or age-unknown evidence stops with
`evidence-expired` before sealing, landing, tagging and publication, including
a publication still pending after the tag exists. Before the seal, revalidate
with `SUPERSEDE=1`; once sealed or tagged, publish a new version. Only the
read-only verification of an already published release ignores expiry.

The publication-policy check fetches the current `main` into the controller
clone and compares the policy at exactly that commit, again after landing (a
server-side merge may absorb a concurrent policy change). A fetch failure is
infrastructure (`network`), not a policy verdict. The policy includes the image
list and both image workflows.

## Status, abandon and doctor

```sh
make release-status VERSION=vX.Y.Z    # read-only: phase table, first error and recovery, advisory CI
make release-doctor [LINUX_HOST=...]  # read-only inspection; EXERCISE=1 for owned operations
make release-abandon VERSION=vX.Y.Z   # delete this attempt's own draft, claim and state
```

`release-status` shows each phase, the first error with its recovery, each
of the four native outcomes with its host and reason, each image (`pending`,
`pushed; version tag pending`, `tagged`, `verified`, `built` in a rehearsal, `pending` with the image run, or `LEFT OUT` with the reason and the command that adds it later), the dry run of the tagging job, and the age and result of the latest
`main` and nightly gates. A native check with no result yet,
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
leaves images pushed by digest to the nightly clean-up: they have no tag. It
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
downloads, native results, release evidence and the timing records.
A lost state directory recovers the Linux destination from the remote claim and,
once sealed, the native records from the sealed evidence. Lost timing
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

The text output shows, per sample, its cohort, condition, outcome,
completeness with reasons, the main durations and the critical path with each
segment's source; then each cohort's sample count, percentiles, failures and
target verdicts. Samples are marked `REAL-MEASURED` only when they qualify for a
percentile, otherwise `SOURCE-OBSERVED` or `MODELLED`. With fewer than 10
qualifying samples p50 and p95 are blank and `UNMEASURED`. The rollups
that acceptance is judged on, the separate historical-selection rollups and the
detailed component timings are in the JSON output only. JSON includes local file paths.

Every current attempt has the same four real-host checks. Samples recorded
under an earlier requirement set or inventory, which carried Docker Sandboxes
checks and a Mac-only or Linux-selected choice, keep their recorded requirement
set and selection and are reported as historical; they are never relabelled as
measurements of the current policy and never pooled with current samples.

For each sample the text report also names the version, commit and generation,
the stops in order, invocation, attempt and retry counts, admission, hosted queue/build/download/CI, host checks and each
check, seal/upload, publish/anonymous verification, pauses, recovery, the time
to the last stop, and whether this one release met the under-60-minute and
45-minute normal-path targets. A release with images adds one `images:` line:
build run, tagging and anonymous verification. A release that left images out
names them on a line of its own. Phase groups are the union of their intervals and
overlap one another: never add them. `unknown` means unavailable, not zero.
Per-job queue and run times and artifact transfers are in
`samples[].components` of the JSON output. The report required after a release
is described in [AGENTS.md](../../AGENTS.md#release-reliability-and-timing).

Exit 0 means a report was produced, whatever it says, including `MISS` and
`UNMEASURED`. Exit 2 means bad arguments, no readable input or an output failure.
A ledger written before the current format (event schema 3, requirement set
`release-current-v4`; the JSON report is analysis schema 2) still loads, as a
historical record, and is never rewritten. Definitions and acceptance rules are in
[release-measurements.md](release-measurements.md).

## Rehearsal

```sh
make release-rehearse [REPEAT=N]   # layer 1: no network
make release REHEARSE=1            # layer 2: real GitHub and hosts, no publication
```

`release-rehearse` drives the production state machine against a directory
standing in for GitHub and scripted hosts, injecting one fault at a time:
unreachable host, killed command, transient and product CI failures, lost
responses, partial uploads, moved `main`, tag and verify retries, failed, private,
unrecorded or partly tagged agent images, a second
owner and incomplete evidence, plus Apple and Docker cases such as blocked,
failed, timed-out, interrupted, tampered, short or stale results, a changed
Linux destination, retained schema 1 attempts, an upload that times out (alone or followed by a
lost response) and a controller-only repair that reuses verified evidence.
`cargo xtask release rehearse --list` names the registry. Each scenario asserts one primary error, one
recovery, what was not repeated and the final published state. Reports are
written to `target/release-rehearsal/`. Its latencies are modelled; they are
behavioral evidence, not wall-clock evidence.

`make release REHEARSE=1` runs from any branch against real GitHub, both real
hosts and their Apple Containers and Docker services. The
[Linux host rules](#linux-host-and-resume) are the same as for a release: pass
the same `LINUX_HOST` on every invocation, or rely on the saved host. A finished rehearsal keeps its local
state; remove it with `make release-abandon VERSION=vX.Y.Z REHEARSE=1`, after
copying any evidence and timing ledger you want, before starting the next one.
Rerunning an abandoned rehearsal on the same commit and version adopts its
earlier hosted runs; use a new commit when the builds must run again, as a timing
sample requires. It pushes to a `rehearsal/<nonce>` branch, uses a separate claim,
builds a draft, then stops before landing and deletes its draft. It can never
land, tag or publish (`rehearsal-refused`). It needs `release.yml`,
`images.yml`, `images-tag.yml` and the current `ci.yml` on the default branch. It measures prepublication work only.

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
  musl and dependency or helper-scan result in changes that never ran the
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
- Apple and Docker results describe the service versions the hosts ran. A
  Docker or Apple Containers service or CLI change after a passed result does not
  rerun it; the recorded CLI path, digest and version are shown in the
  confirmation and status output. `SUPERSEDE=1` before the seal starts a new
  attempt.
- Reproducibility of the shipped bytes is observed only for Linux x64 default in
  the nightly; the four shipping target/feature combinations are not covered by
  a reproduction check.
- A historical Linux builtin upgrade is not claimed: no Linux predecessor
  exists, and a missing predecessor is blocked evidence, never a pass.
- The post-landing `main` gate does not prove R; the release gate does.
- Native results are produced on operator machines and are not Actions
  attestations; build provenance of every asset is. This matches the existing
  trust root: the operator's login already tags and publishes.
- GitHub's registry cannot make a tag immutable. The workflows refuse to move a
  `vX.Y.Z` image tag, but anyone with write access to a package could. The
  nightly compares every release tag with its seal and fails on a difference, on
  missing evidence and on a version tag that no seal names; it detects such a
  change but does not prevent it. Users who pin a digest are unaffected.
- Images are tagged just before the release becomes public, so for a short time,
  or longer if publication stops there, version tags exist without a release.
- The dry run cannot prove everything the tagging job does after the Git tag:
  writing a tag, reading the Git tag, and being dispatched at a tag instead of a
  branch. If one of these is broken, the Git tag exists while the draft stays
  private, and the workflow at the tag cannot change. A changed package
  permission is repaired and the command repeated; a defect in the workflow
  needs a new version.
- `images.yml` refuses a nightly off the default branch, but the check is part of
  the file. Anyone who may push a branch and dispatch workflows can edit it there
  and push or tag an image. Unedited, a `release` dispatch from a branch pushes an
  untagged digest only. Attestations name the commit, branch and workflow, and
  the release accepts only R's.
- `ghcr.io` and the vendors' installers are required during a release. The agent
  version of an unpinned agent is whatever its installer served that day; the
  seal records it.
- A release that left an image out has no version tag for that agent until
  `make release-image` has run; nothing reminds the maintainer except the nightly's
  note and `release-status`. The release notes do not mention it unless the
  maintainer adds it.
- A late image is built from the release's source, but at a later time: its base is
  rebuilt then and is not the released `awman-base` digest, and its agent is the version
  served that day.
- The file that names a late digest is not bound to the Git tag, because the seal
  is older. Someone who can write the state branch could name another digest
  there, but only one that `images.yml` attested for the release commit, and only
  for a name that the seal left out.
- `make release-image` has no lock and no timing ledger. Two operators may both
  build; the first recorded digest wins. An untagged digest is subject to the
  nightly clean-up, so a recorded late image should be tagged soon. A nightly that runs between the
  record and the tag reports the tag as missing once.
- The Linux host, Apple Containers and Docker are required dependencies. An unavailable one retains valid work and publication waits.

Not weakened: no host agent execution, no credential sent to the Linux host, no
self-hosted runner, and the tag exists only at the commit every attestation
names.

## Verifying a published release

Anyone can verify an asset with
`gh attestation verify <file> --repo prettysmartdev/awman --signer-workflow prettysmartdev/awman/.github/workflows/release.yml`
and compare it with the release's `SHA256SUMS`; see
[docs/11-runtimes.md](../../docs/11-runtimes.md). Images are verified with
`images.yml` as the signer; see
[docs/04-security-and-isolation.md](../../docs/04-security-and-isolation.md#verifying-a-default-image).

