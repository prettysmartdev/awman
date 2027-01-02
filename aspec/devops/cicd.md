# Continuous Integration and Deployment

The manifest test system is the only supported path. See [replacement-ledger.md](replacement-ledger.md) for coverage decisions and evidence. Release publication is one command; see [release.md](release.md).

The Linux x86_64 builtin PR build and release jobs run on Ubuntu 22.04 to
preserve the published GNU executable's glibc 2.35 baseline. Default-feature
Linux PR suites remain on Ubuntu 24.04, and the musl static smoke remains
separate. Release asset production rejects any newer or unrecognized glibc
symbol requirement before publishing its build record.

Platform: GitHub Actions

What CI runs is defined once, in `ci/gates.toml` (the **gate manifest**). The CI
workflows `ci.yml`, `nightly.yml` and `ci-retry.yml` are **generated** from it by
`cargo xtask gates render`; `cargo xtask gates check` (the first step of every
`ci.yml` run, and the `xtask-gates` suite) fails on any difference between the
manifest, the generated files, the Makefile contract and this document's
contract block. Change the manifest, re-render, never edit a generated workflow
by hand. The other workflows are hand-written and checked by the workflow lint;
`images-check.yml` is generated from `images.yml` by
`cargo xtask images render-check`. How tests are written and organised is in [testing.md](testing.md);
the release procedure is in [release.md](release.md).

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

## Gates

A gate is a named set of suites on named build cells. A suite is a set of tests
of one tier; a build cell is one compilation (platform × feature set × profile)
whose test archive is reused by every dependent test job within that gate.

| Gate | Runs on | Contents |
|---|---|---|
| `pr` | pull requests and merge groups | every lint (fmt, clippy, architecture, hygiene, shell, workflows, deny, notice), doctests, the `unit` and `component` tiers on Linux x86_64, macOS arm64 and Windows x86_64, the `boundary` tier on Linux with Docker, the builtin-feature unit tests on Linux arm64, the xtask, release-contract, pipeline and CI-helper suites, and a static musl build smoke |
| `main` | pushes to `main`, or `workflow_dispatch` with `gate=main` | the full hosted `pr` gate; no hardware runner is required |
| `release` | `workflow_dispatch` with `gate=release` and a `key`, started by `make release` | four Linux x86_64 default cells: security, builtin parity, offline boundary and release contract. The remaining unit, component, boundary and xtask suites run in `pr`, `main` and `nightly` and are advisory for unmerged release source |
| `nightly` | 03:23 UTC schedule | everything in `main`, plus hosted soak suites and the nightly modes below |
| `nightly-artifacts` | nightly | six artifact suites (smoke, entrypoints, switches, dependency/helper scan, upgrade policy, measurement) on each of the four shipping target and feature configurations |
| `nightly-kit` | nightly | the standalone native-kit relocation contract |
| `native-diagnostic` | operator only: `make validate-native` on the host being diagnosed | broad native guest, boundary, soak and Linux replacement/upgrade breadth; no hosted job is rendered for it |

The `release` gate has a 15 minute budget and runs in parallel with the four
asset builds and the image build. A previous `pr`, `main` or `nightly` run may satisfy it only when
authenticated evidence proves every required cell at the exact release commit.

**What blocks a release.** (1) The `release` gate. (2) For each of the four
shipping assets, an attested build by `release.yml`, then the three exact-byte
smoke suites (smoke, entrypoints, access reduction) on that asset's hosted OS.
(3) Four native checks on operator machines, narrowed to the tests named in
the release plan: signed offline boot and persisted-state upgrade of the macOS
asset, an Apple Containers session with it (suite `artifact-apple-smoke`),
offline KVM boot of the Linux amd64 asset and a Docker session with it (suite
`artifact-docker-smoke`). (4) Every default agent image built, tested, attested
and recorded by `images.yml` at the release commit, then tagged by
`images-tag.yml`. (5) Anonymous verification of the
published bytes and images. Nothing else blocks. CI evidence is verified by
the same gates-owned verifier exposed by `cargo xtask gates verify-release-evidence`,
called in process by the release controller; native results are
re-derived from their raw files by the release command; neither is trusted from
a summary. The Apple and Docker suites appear in no gate cell and in no workflow. Attempts retained from earlier releases keep the requirements they were created with and are read-only history.

**What moved off the release path, and where it runs now.**

| Coverage | Now |
|---|---|
| macOS and Windows host unit/component suites, arm64 builtin units, musl, lint, doctests | `pr` and `main`, inherited by `nightly`; advisory for unmerged release source |
| Artifact dependency/helper scan, upgrade policy, measurement on all four assets | `nightly-artifacts` |
| Native guest boot/exec/import/network/builder/strategy, builtin Mac units, guest soak, Apple and Linux Docker, registry and Git boundaries, template, offline and private-memory suites, Linux replacement and published-predecessor upgrade | `native-diagnostic`, run by an operator with no schedule. A missing predecessor or infrastructure is blocked evidence, never a pass |
| Standalone kit relocation | `nightly-kit` (it now also removes the duplicate `tests.tar.zst` before relocating, proving the minimal kit layout) |
| Source fixture-configuration resolver regression, compiled by release admission | `component-data` in local, `pr` and `main` (advisory for unmerged release source) and doctor `EXERCISE=1`; every hosted exact-asset fixture entrypoint, including Windows and ARM64, stays required. Residual risk: a release-only fixture defect surfaces after hosted builds, still blocking publication |
| Reproduction of the four shipping assets | removed as a release blocker; the nightly `repro-build` observes only Linux x64 default |
| Duplicate main-gate, candidate and promotion gates | removed |

`ci/release-coverage-baseline.json` and `ci/release-coverage-migration.json`
record every moved or deleted cell with its destination; `cargo xtask gates check`
rejects a missing row or a filter narrowed without a recorded decision. The
stated residual risks are in [release.md](release.md#residual-risks).

**Selection.** On a pull request only the suites whose declared `paths` changed
are selected, with the exceptions printed in the manifest's `[selection]` table
(`Cargo.toml`, `Cargo.lock`, `rust-toolchain.toml`, `.cargo/`, `ci/`,
`.github/`, `.config/`, `xtask/`, `crates/awman-test-support/`, `Makefile`,
`tools/`, `third_party/` and anything unknown) which select the full `pr` set.
Unit, lint, doctest and parity suites are always selected. Merge-group and
`main` runs always run the full set. Pull requests require a base commit for
changed-path selection; full-gate dispatches do not need one. A plan that fails,
a missing pull-request base commit or a truncated diff is non-green, never an
empty selection.

**Evidence.** Each test job writes `run.json`, the selected test inventory,
JUnit and failure records. The `gate` job reconstructs
the expected set from the manifest and the commit itself, checks that shard
sets are disjoint and complete, requires every expected job to have succeeded
and every cell to have evidence, and only then reports success. A missing job,
renamed job, empty suite, unexpected skip, duplicate or unknown test id, expired
quarantine or override, or a job that produced no evidence fails the gate.
Capability loss is `blocked`, which also fails the gate; nothing is ever
reported as passed because it was skipped.

## Workflows

| Workflow | Trigger | Purpose |
|---|---|---|
| `ci.yml` (generated) | pull request, merge group, push to `main`, `workflow_call`, `workflow_dispatch` (`gate` is `pr`, `main` or `release`; `ref`, `key`) | the `pr`, `main` and `release` gates, and the base of `nightly` |
| `nightly.yml` (generated) | daily schedule, `workflow_dispatch` | the `nightly` gate and its modes |
| `ci-retry.yml` (generated) | a finished `ci.yml` run | for a failed push run on `main` only: re-run the failed jobs when every one of them never got a hosted runner (no step ran, no runner assigned, GitHub's "was not acquired by Runner" annotation). A job that ran and failed is never re-run. At most three re-requests per run; the rule is `ci/rerun-unacquired.sh` |
| `release.yml` | `workflow_dispatch` (`asset`, `version`, `commit`, `key`) | one asset per run on hosted runners: `produce` builds, signs and attests the exact bytes and its native kits (two each for `awman-macos-arm64` and `awman-linux-amd64`); `validate` verifies the attestation, smoke-tests those bytes and writes the build record |
| `images.yml` | daily schedule (04:41 UTC), `workflow_dispatch` (`mode` is `nightly`, `release` or `rehearse`; `version`, `commit`, `key`, `image`) | build, test, push by digest and attest the default agent images; move `nightly` and clean up in nightly mode |
| `images-check.yml` (generated from `images.yml`) | pull requests that change the templates, the image list, the image code or its workflows | the same plan, build and test jobs, with no write permission and no push |
| `images-tag.yml` | `workflow_dispatch` (`version`, `commit`, `key`; `dry_run`, `seal_sha256`, `state_branch`; `late_image`), sent by `make release` and `make release-image` | point the `vX.Y.Z` tag of each sealed image at its sealed digest; with `dry_run`, check everything and write nothing; with `late_image`, tag one image that the release left out |
| `fixtures.yml` | `workflow_dispatch` | pull the reviewed Alpine digest, derive and attest the architecture-specific (arm64 and amd64) guest fixtures, publish an immutable fixture prerelease that is never marked Latest |

Fixture releases use `fixtures-<source commit>` tags and remain downloadable by
their exact tags for digest pinning. They contain test inputs, not awman
executables, so publication marks them as prereleases and explicitly excludes
them from GitHub's Latest release selection. The workflow and `make fixtures-pin`
check `releases/latest` after publication, clear an older fixture release's
Latest designation if necessary, and refuse to finish while any fixture tag is
Latest.

`make fixtures-pin` is the maintainer's one-time preparation command on a clean
branch based on `origin/main`. It dispatches `fixtures.yml` at the current
`main`, waits for the run or reuses its complete immutable fixture release,
downloads the assets, verifies both architectures with `cargo xtask fixtures
pin`, checks the manifest and commits the reviewed pins. It stops if `main`
moves before dispatch or if the branch's fixture inputs differ from `main`.
`make release` only consumes the committed pins and never publishes fixtures.

### Agent image workflows

`ci/agent-images.toml` lists the images, the agents that are not published with
the reason, the size limits and the clean-up age. An agent is published only
when its licence review allows it, and one that needs an agreement only once
that is recorded as `agreed`. `cargo xtask images check` fails when an agent
template has no entry, and when `images-check.yml` differs from `images.yml`.

| Job of `images.yml` | Does | Writes |
|---|---|---|
| plan | validates the inputs and the commit, lists the images | nothing |
| base, agent | build each image once per platform on a native hosted runner, test it from the inside, export it as an OCI layout archive, run the offline test again on the exported digest and check the export from the host | nothing |
| accept | runs `boundary-agent-images` ([testing.md](testing.md#default-agent-images)) on each archive and reports the SHA-256 of each accepted one as a job output (`accepted_amd64`, `accepted_arm64`), which no other job can overwrite as it could an artifact | nothing |
| publish | hashes the archives against those outputs, unpacks them itself, checks configuration and layers again without running anything from the image (`xtask/src/images/inspect.rs`), joins both platforms, makes one SBOM per platform with a checksum-pinned `syft`, pushes by digest, attests the image, the SBOMs and the record, then moves the nightly tags | `packages`, `id-token`, `attestations` |
| cleanup | removes old versions (nightly only) | `packages` |
| release-tags | starts from the published releases and compares each `vX.Y.Z` image tag with the digest that release sealed (nightly only). From the first release with images on, a missing Git tag, state branch, seal or image tag fails, and so does a version tag that no seal names (`xtask/src/images/audit.rs`). The one exception is an image that the seal lists in `images_left_out`: its tag may be missing until `make release-image` has recorded it, and is then compared with that record | nothing |
| verdict | fails the run when a job failed or an image has no record, and names both | nothing |
| report | scheduled runs only: opens one issue for an image that failed two scheduled runs in a row, comments on it, and closes it when the image passes | `issues` |

The one job of `images-tag.yml` has `packages: write` and reads attestations. No
other job in the repository can write packages, and only the `report` job above
writes issues for images. For these two workflows the lint
(`xtask/src/gates/render/workflows/policy.rs`) also:

- allows no trigger but `schedule` and `workflow_dispatch`;
- rejects any use of the `secrets` context (the job's own `github.token` is the
  only credential) and any environment;
- rejects an expression inside a script (values are passed through `env`);
- rejects `uses`, `container` and `services` on a job, and local or container
  actions in a step;
- requires `persist-credentials: false` on every checkout.

**Late images.** A release may [leave out an image](release.md#releasing-without-an-image)
that failed to build. `images.yml` with `image` (release mode only) builds that one
image later, at the Git tag, and `images-tag.yml` with `late_image` tags it. The
digest then comes from a second accepted source, `late-image-<name>.json` on the
release-state branch. It counts only for a name in the sealed
`images_left_out`, and only with an attestation of `images.yml` for the release
commit. `release-tags` accepts a missing tag only for such a name while no file
exists, and otherwise compares the tag with the file.

Images are never rebuilt between test and push. The publishing tool is compiled
before a job logs in to the registry.

**Nightly rule.** A nightly runs one at a time, and a manual one is refused off the
default branch. An image is published when it has no `nightly` yet (a read that the
registry refuses counts as none for this decision only), when its
agent version, its inputs (base recipe, template, checks) or its Debian digest
differ from the current nightly, or when that nightly is at least
`nightly_refresh_days` (7) old. Otherwise nothing is pushed. The fixed tag
`nightly-YYYYMMDD` is written first and `nightly` moves last, so a failure at any
earlier step leaves `nightly` on the last good build. A second, different build
on one UTC day is refused, because the dated tag is fixed. `nightly` never moves to
an image built earlier than the current one, so re-running an old job cannot
turn it back. A failed agent image
does not stop the others; a failed base stops all of them. There is no `latest`
tag, and only `images-tag.yml` writes `v*` tags.

**Clean-up rule.** Kept: every `v*` tag, `nightly`, any tag of unknown form,
dated nightlies and anything else younger than `nightly_keep_days` (30), and
every platform manifest and attestation that belongs to something kept. An
attestation is recognised by its `sha256-…` tag or by the `subject` of its
manifest. The rest is deleted, an index before the manifests it names and an
image before its attestations; if one deletion is refused, what that version
names stays too. That includes what superseded, abandoned or unfinished releases pushed by
digest; the age limit exceeds the 14 days for which release evidence is valid.
Nothing is deleted when a listing or manifest cannot be read, two full listings
differ, the registry names a tag that the listing lacks, a kept index names an
unlisted manifest, or a package has 5000 versions or more. One clean-up runs
per package at a time. GitHub refuses to delete a public version with more than
5000 downloads; that is reported and does not fail the run. `cargo xtask images cleanup --dry-run` prints the plan.

### `ci.yml` job graph

`plan` → `lint`, `build-*`, `test-*`, `boundary-linux-docker`, `static-musl`,

- `plan` checks out the commit, runs `cargo xtask gates check`, resolves the
  gate from the event, selects suites from the changed paths and emits the build
  matrix and shards.
- `build-<build>` compiles one build cell, writes a nextest archive, the
  expected-test list and the digests of both. `build-linux-x64-default`,
  `build-macos-arm64-default`, `build-windows-x64-default`, and
  `build-linux-arm64-builtin`.
- `test-<tier>-<platform>` downloads the archive, verifies its SHA-256 against
  both the job output and `archive/digests.json`, then runs the shard's suites
  with the pinned nextest. Jobs need only `plan` and their own build.
- `lint` runs fmt, clippy, architecture lint, hygiene, shell lint, workflow lint,
  `cargo deny`, the third-party notice check and doctests.
- `ci.yml` selects no hardware cells. Native evidence comes from the release
  command's own native checks, never from a workflow runner.
- `gate` (job and status name `gate`) aggregates evidence and writes the step
  summary: tier × platform matrix of passed/failed/blocked/skipped/not-selected,
  slowest tests, quarantine and override state, cache statistics and the
  `reproduce` line of every failure.
  Partial reruns may reuse successful jobs' artifacts from an earlier attempt
  of the same authenticated run. The current attempt must still report each
  required job successful, and source, job, shard and complete passing test
  inventory must match. Zero, future or malformed producer attempts and
  artifacts from another run or source are rejected.

### `nightly.yml`

The scheduled artifact jobs take their 90-minute cold-job budget from the
`nightly-artifacts` gate. They compile both the optimized shipping executable
and separate debug test drivers: the same candidate's Mac builds took about
34 and 23 minutes respectively, before fixture setup and validation. This
budget includes both profiles; it changes no test deadline or selected suite.
The Mac job retains source/run/attempt-bound compiler and validation resource
observations even when enumeration has not yet produced test evidence. Missing
or incomplete inventories still fail the strict verdict.

`full` (the `nightly` gate through `ci.yml`), the `nightly-artifacts` jobs (one
per shipping asset), and `kit-relocation`
reports, plus:

- `flake-hunt`: hosted tiers five times with recorded shuffle seeds under CPU
  contention; any intermittent failure opens a `flaky-test` issue with its
  failure record. A separate Linux archive producer has no dependency on
  `full`; it uses the same complete build renderer and publishes independent
  archive, inventory and binary digests. All five repetitions reuse that archive
  and verify all three digests. A native cancellation in `full` cannot suppress
  them. Workflow cancellation, a failed producer or missing digests leaves the
  hunt incomplete; all five complete repetitions and the full gate remain required.
  Each repetition has a 90-minute job budget and up to 85 minutes of 90% CPU
  contention, stopped and joined when its test command ends. Executed one-hour
  limits interrupted the 5,106-case workload after 3,824 and 4,828 retained JUnit
  cases, with no test failure in either partial inventory. Daemon, pipeline and
  xtask invocation time dominated; two complete repetitions took about 43 and
  55 minutes. The longer windows cover setup, the complete workload and cleanup;
  suite assertions, test deadlines, retries, selection and all five repetitions
  remain unchanged. Historical timeouts and incomplete inventories stay nonpassing.
- `seeded-defects`: runs known defects from `ci/seeded-defects/` against an
  isolated clean-HEAD baseline and patched checkout. Fresh JUnit output detects
  product failures; each run retains `seeded-defects.evidence`. Compiler
  failures, stale inputs, surviving defects, pipeline faults and blocked
  infrastructure are non-passing outcomes, never detected defects.
  Its 60-minute job budget includes cold compilation, every registered patch's
  clean baseline, expected-red and restored suites, and checkout cleanup.
  Individual test deadlines and complete per-phase inventories are unchanged;
  retained phase evidence from a cancelled producer does not pass the check.
- `mutation`: `cargo-mutants` on `src/data` and `src/command`, sampled. Freeze
  the complete daily sample early, using the immutable workflow invocation's
  UTC creation date rather than the queued worker's clock. Keep that timestamp
  with the plan so midnight and retries cannot resample the run. Start its 128 partitions after coverage
  terminates so the fan-out cannot hold coverage behind its worker queue.
  Coverage failure or missing coverage evidence does not skip any mutant:
  partitions run with a successful plan unless the workflow itself is cancelled.
  Both diagnostics still require their full inventories for completion.
- `coverage`: `cargo-llvm-cov` per layer; diagnostic.
  Coverage and mutation stream Linux memory, cgroup pressure and disk observations
  to their job logs and retain them with their evidence. A runner shutdown without
  a completed inventory remains nonpassing; resource observations do not supply
  missing results or establish a shutdown cause by themselves.
  Each of the two mutation workers uses one Cargo compiler job, with the
  tool's shared jobserver disabled so it does not override that limit.
  Parallel library and test-library builds in both workers nearly exhausted the
  observed hosted memory/swap budget before an interruption; the shutdown
  cause itself is unproven. This changes compilation scheduling, not the
  selected mutants, test workers, assertions or job deadline.
- `repro-build`: two clean-room unsigned Linux x86_64 default builds compared
  with each other; non-blocking. The four shipping target and feature
  combinations are not covered by a reproduction check.
- `audit`: `cargo deny check advisories`.
- `ci-trends`: p50/p95 per gate, queue time, flake rate and cache hit rate
  from the last 30 days of `timing-*` artifacts.

Timing history records measured invocation wall time (including runner startup)
from `run.json` and individual outcomes from the inventories and JUnit. Shard
sizing uses complete, successful, disjoint partitions: their durations are
summed and their test IDs combined before calculating a suite median. Duplicate
downloads count once, and attempts and build cells are kept separate. Main-gate
budget history uses one wall-span measurement per run's latest attempt, rather
than adding parallel suite durations. The span runs from the first completed
predecessor's start to the last predecessor's finish; it excludes aggregation.
Queue time is the longest predecessor queue. Unmeasured invocation queue and
cache values remain unknown, rather than being reported as zero or cache misses.
Actions job timestamps are diagnostic only: missing, malformed or inverted
timestamps leave gate queue and execution measurements unavailable (`null`) and
do not affect the verdict. Required job success, provenance, artifacts and exact
test coverage still determine admission. Timing history retains the verdict
without inventing a duration; unavailable measurements do not enter percentiles
and break a sequence of measured main-gate budget overruns.

## Pinned inputs

- Toolchain: `rust-toolchain.toml` (1.94.0), repeated per platform in the manifest.
- Runner images: every platform records the hosted image version it was
  validated on in `ci/gates.toml`.
- Test runner and lint tools (`cargo-nextest`, `actionlint`, `shellcheck`,
  `cargo-deny`, `cargo-llvm-cov`, `cargo-mutants`) are pinned with versions, and
  where a release archive exists with per-platform SHA-256 digests, in the
  manifest's `[tools.*]` tables; `cargo xtask ci install-tool` verifies the digest
  before use. The versions are listed in [localdev.md](localdev.md).
- Every action in every workflow is pinned to a full commit SHA with its release
  as a trailing comment (`# v7.0.1`); `dtolnay/rust-toolchain` is pinned to the
  `stable` branch head and always given an explicit `toolchain:`. The workflow lint
  rejects a tag or branch reference. Update a pin by resolving the new tag to its
  commit and editing the manifest or renderer, not the YAML.
- Default agent images: the Debian base image by digest, Node.js and uv by
  version and checksum in `templates/Dockerfile.base`, and in `images.yml` the
  BuildKit builder by digest and `syft` by version and checksum. Debian packages and the installers of unpinned agents are not
  pinned; the image's labels and SBOM record what was installed.
- Caches (`actions/cache`) are keyed by the schema, build cell, platform image,
  triple, toolchain, profile, features, packages, nextest pin, manifest version,
  `Cargo.lock`, `rust-toolchain.toml` and `.cargo/config.toml`. On a miss the
  newest cache for the same scope, build cell and toolchain is restored instead
  (cargo rebuilds what changed), so a dependency change does not force a cold
  build. Caches are saved only on pushes to `main`. Release builds use no cache
  at all. Build jobs allow 60 minutes so a genuinely cold build still finishes.

## Runners and trust

| Label set | Used by | Registered by |
|---|---|---|
| hosted `ubuntu-24.04`, `ubuntu-24.04-arm`, `ubuntu-22.04`, `macos-15`, `windows-2025` | every workflow job, including `release.yml` | GitHub |

No workflow uses a self-hosted runner, an environment, a release secret or a
local `uses: ./` action in `release.yml`; the workflow lint rejects each.

- Hosted VMs cannot boot a guest (macOS guests cannot nest Hypervisor.framework).
  Guest boot and the Apple Containers and Docker smokes are therefore done
  by the release command on the operator's Apple Silicon Mac and on a Linux
  host reached over SSH, not by a runner. No self-hosted
  runner executes repository workflows. Those hosts execute the already
  attested bytes, from a prebuilt, digest-bound kit for the native checks; no checkout, Cargo or
  compile happens on them, and no GitHub token is sent to the Linux host. Their
  results are operator evidence, not Actions attestations.
- `release.yml` has top-level `contents: read`. Only the `produce` job holds
  `id-token` and `attestations` write, and `validate` only reads. Neither can
  create a release; the operator's login does that.
- `ci-retry.yml` has top-level `contents: read`; its one job holds `actions: write`
  to re-run failed jobs, checks out nothing and runs only the inlined script.
- `images.yml` and `images-tag.yml` also have top-level `contents: read` and grant
  write scopes [per job](#agent-image-workflows). They push and tag container
  images with the job's own token; they cannot create a release or a Git tag.
- Before a long run the release command checks, for every local workflow call,
  that the callee's permissions are within the caller's grant (the
  permission-closure check), and that the dispatched workflows match the pinned
  plan.
- Require approval for fork pull-request workflows from all outside
  contributors, and do not send secrets or write tokens to fork pull requests.
- Top-level `permissions: contents: read`; write scopes are granted per job and
  never to a job reachable from a pull request. No `ci.yml` job can write.
- Push-triggered `ci.yml` runs only for `main`; branches the release command
  creates (`release/`, `rehearsal/`, `awman-release-state/`) never enqueue push CI.

## Repository settings

The release procedure requires no organization runner group, workflow
allowlist, release environment, branch protection, PR approval rule, merge
queue, tag ruleset or promotion App. It needs a `gh` login with repository
write, which preflight checks against the actual rules. The command lands the
validated release commit itself (fast-forward, or a server-side merge commit
when `main` moved) and creates the tag with that login.

The default `GITHUB_TOKEN` should be read-only; allow only pinned actions; keep
`timing-*` artifacts for at least 90 days; create the `flaky-test` issue label. The default agent image packages need a
[one-time setup](release.md#one-time-package-setup): public, with the Admin role
for this repository's Actions.

## Versioning

- Semantic versioning. Major version bumps reserved for incompatible CLI or on-disk format changes.
- The `Cargo.toml` `version` is the source of truth. The release tag is `v<Cargo version>`.
- Release tags are plain `vX.Y.Z`. Pre-release suffixes (`v1.2.3-rc1`) are not supported: the release command refuses any other version.
- `docs/releases/v<version>.md` MUST exist before a release starts. `make release` publishes it as the GitHub Release body.

## Publishing

- Binaries: GitHub Releases. Each release has four executables
  (`awman-linux-amd64`, `awman-linux-arm64`, `awman-macos-arm64`,
  `awman-windows-amd64.exe`) and `SHA256SUMS`. Every executable carries a GitHub
  build provenance attestation; users verify it as described in
  `docs/11-runtimes.md`.
- Default agent images: `ghcr.io/prettysmartdev/awman-*`, for `linux/amd64` and
  `linux/arm64`, tagged `vX.Y.Z` with each release and `nightly` between
  releases. Each has a build provenance attestation, and each platform an SPDX SBOM
  attestation. See `docs/11-runtimes.md`.
- A release is built once, validated as those exact bytes, sealed as a draft and
  published by turning that draft into a release after one confirmation. A
  published tag and published assets are never moved or replaced. Asset uploads
  and readbacks are bounded transfers (900 s per file) reconciled by name, size
  and digest before any retry, and publication and public verification require
  exactly the sealed asset inventory ([release.md](release.md#uploads)). The
  whole procedure, recovery and rollback are in [release.md](release.md).
- Source: pushed to `main` after PR review, or landed unchanged by `make release`
  from the validated release commit.
- No crate is published to crates.io.

## Required gates before merge

- The `gate` check from `ci.yml` passes . It covers lint, hygiene, `unit` and `component` on Linux,
  macOS and Windows, the Docker `boundary` tier and the static build smoke.
- `make architecture-lint` is clean (enforced by the `lint` job).

## Local pre-push parity

Run `make pre-push` before pushing: `make check` (every lint plus the unit tier of
the crates you changed) and `make test` (the `unit` and `component` tiers for
your host, both backends, with the same pinned runner and profile CI uses). The
`boundary`, `guest` and `artifact` tiers need named host resources; see
[localdev.md](localdev.md). A CI failure is reproduced from its failure record,
see [testing.md](testing.md#reproducing-a-ci-failure).

## Evidence limits

The four required native checks run only through `make release`, on exact attested bytes, and a missing, blocked or short result prevents sealing. No hosted-Mac compilation or Linux pass is native runtime proof. `make validate-native` is a broad operator diagnostic whose evidence directory is checked with `cargo xtask native-validation verify DIR`; it is not part of a release and cannot authorize one. Guest fixtures are pinned to published, architecture-specific archives; a pending pin blocks. Native results are operator evidence, not Actions attestations. Real native boot and upgrade, the real Apple Containers and Docker services, SSH transport, the Windows firewall and complete publication timing are measured separately in [release-measurements.md](release-measurements.md), not claimed by the local tests.

Release readiness is not release evidence: `make release-doctor` is read-only inspection by default, `EXERCISE=1` runs bounded owned operations (`REPAIR=1` is refused), and neither a doctor report nor the readiness cache nor a staged blob can satisfy a native, CI or seal requirement ([release.md](release.md#doctor-modes-and-probes)). Missing infrastructure, including an uncached Linux predecessor and unselected real hosts, is blocked evidence. The release workflow applies an overlong ambient `TMPDIR` on macOS before the unchanged exact-asset smoke entrypoint; no seal, checksum, readback or anonymous-verification rule changed. The release controller's advisory `github.runner-capacity` read (30 s total) is displayed and never gates.

Coverage and mutation results are diagnostics. Performance reports must distinguish cold builds, warm runs and queue time; a single run does not establish p95 or a flake rate. Release timing reports additionally keep samples from earlier requirement sets as historical rather than relabelling them, and count the release from `DECIDED_AT` to the anonymous-verification receipt; an admission-only interval, a `REHEARSE=1` run and a fault-world rehearsal never qualify for publication p50/p95. Ongoing targets are every release under 60 minutes, a normal path of at most 45 minutes and p95 of at most 50 minutes; none is a measured result. Whoever performs a release reports its timing ([AGENTS.md](../../AGENTS.md#release-reliability-and-timing)). The rules are in [release-measurements.md](release-measurements.md). Dependency advisories are reviewed separately from the licenses, bans and sources gate.
