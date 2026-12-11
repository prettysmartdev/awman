# v0.15.0 release preparation and automation review

Release decision: `2026-12-09T17:56:03Z`. Preserve this value as `DECIDED_AT`
on the initial release invocation and every resume, including supersedes.
Preparation started from synchronized `main` at
`e27eca2d4e2ffa74ef9b730d3b4a78461e6c1e85`, on `release/v0.15.0`.

## Scope and findings

Reviewed the Makefile entry points, release admission and phase driver, hosted
workflow generation, asset production and attestation, native kit and SBX
selection, evidence collection, seal/upload reconciliation, confirmation,
landing/tagging/publication, anonymous verification, and recovery/timing paths.
The reference contracts are [the runbook](../devops/release.md),
[testing](../devops/testing.md), and [CI/CD](../devops/cicd.md).

One first-attempt preflight defect was repaired: Linux Docker admission inherited
Docker context/config/API-version overrides, whereas the native kit clears them
and selects `DOCKER_HOST`, defaulting to `unix:///var/run/docker.sock`. A context
could therefore pass admission against an engine the actual smoke would never
use. Admission now selects the kit's endpoint and ignores those same overrides.
The regression test exercises the production supervisor with an owned fake Docker
CLI, both with an unset endpoint and an explicit socket path containing a space.
It failed before the repair. No real Docker service is used by that test.

The release-prep instructions also referred to deleted upgrade scripts, claimed
nonexistent command-validation coverage in the tips tests, and omitted the WSP
crate's explicit version. These instructions now match the manifest test system
and the versioning used by previous releases. Release notes cannot waive the
required native persisted-state upgrade check.

## Preparation

- Bumped the workspace and explicit WSP versions to 0.15.0; refreshed Cargo.lock
  with `cargo update --workspace`, changing only four local package versions.
- Added release notes and updated README, getting-started discovery and tips.
  Verified the existing project, workflow, configuration, Linear and agent guides.
- Reworked the unpublished `0016` blog post in place into one combined post;
  its body is 546 words, excluding headings and code blocks.
- Compared the builtin protocol with v0.14.1: both use `0.7.8/18/awman-1`.
  No allowlist change is needed. The required Mac upgrade smoke still uses the
  manifest's published v0.14.0 predecessor; this is not a claim of testing
  every intervening release or a Linux persisted-state upgrade.

## Validation and service observations

- Release integration targets `ci`, `gates`, `pipeline`, and `release_contract`:
  131 tests passed. This includes offline fault-world release scenarios through
  publication and recovery; these are behavioural evidence, not real publication
  or timing samples.
- Release unit selection (`cargo test --locked -p xtask --bin xtask release::`):
  218 tests passed, including the repaired Docker admission regression.
  The `sbx_validation::` selection passed 62 tests and `test::kit::` passed 13.
  Selections overlap; these are command results, not a unique coverage count.
- `cargo test --locked --lib tips`: two tests passed with `CARGO_BUILD_JOBS=1`.
  The initial parallel build was killed by SIGKILL under memory pressure.
- `cargo xtask gates check`: zero contract gaps. Workflow closure, formatting
  and remote supervisor shell syntax checks passed.
- The generated release plan selects four shipping assets, four native checks,
  mandatory Mac SBX and explicitly selected Linux SBX.
- Both required OCI fixture archives were downloaded anonymously and their
  SHA-256 hashes matched the manifest (arm64 and amd64). No fixture publication
  or repinning is needed.
- The pinned v0.14.0 macOS predecessor was also downloaded anonymously and its
  SHA-256 matched the manifest.
- GitHub's `ci.yml` and `release.yml` workflows were active. The main branch rules
  returned deletion and non-fast-forward protection; tag rulesets were empty.
  These are observations of the connected account, not proof of the release
  Mac's login permissions. Main CI for the source commit was queued when checked.
- Local links in edited user docs resolve. All 128 dashboard tips were checked
  for duplicates and the 100-character limit. Named commands were reviewed
  against the generated command reference.
- The skill's metadata is unchanged and its references were checked. The bundled
  Python skill validator could not run because this environment has no Python.

## Linux prerequisite preparation

After the maintainer authorized SSH access and setup, the selected Linux x86_64
host was checked using its noninteractive release account. `/dev/kvm` is readable
and writable, the account belongs to the Docker and KVM groups, glibc is 2.41,
Git is 2.47.3, Docker is 26.1.5, Buildx is 0.13.1, SBX is 0.54.1 and signed in,
and `/tmp` has 6 GiB free. The production SBX probe reports no missing tools.

The existing `default` Docker-driver builder used the classic image store,
which would block Linux SBX admission. Created, selected and bootstrapped a
dedicated `awman-release` Docker-container builder (BuildKit 0.35.1). It remains
running as a release prerequisite. No Docker daemon restart was needed.

Executed the production `release.sh` probe, stage, OCI export admission and
absence check over SSH. Export succeeded with a nonempty 7,168-byte OCI archive,
the Docker configuration stayed unchanged during the exercise, and the owned
scratch directory was removed. Also ran the repository's Linux SBX diagnostic
payload: version, session, create, inspect, exec, run, stop, restart, remove and
cleanup all passed, with a verified workspace round trip and no remaining
sandbox. These are prerequisite and shell-lifecycle observations; they do not
replace the release's checks of the final exact asset.

Local logs, the release plan and Linux receipts are retained in the ignored
`target/release-prep-v0.15.0/` directory. No release timing sample is inferred
from these diagnostics.

## Operator hand-off and remaining evidence

No release, doctor, fixture publication, push, remote rehearsal, tag or merge was
run. Linux prerequisites and its SBX shell lifecycle were checked as described
above. The Apple Silicon release Mac and the four final shipping binaries still
need their real checks. An audit and simulated recovery tests do not guarantee a
first-attempt release. Run the doctor on the prepared release Mac before starting
publication; it will recheck both hosts.

This clone already has a Linux destination saved in its local Git config.
The maintainer selected checks on both Mac and Linux, including both SBX smokes.
Pass that destination explicitly as `LINUX_HOST` on the doctor, initial release
and every resume. Linux SBX requires an OCI-capable running Buildx builder.
Omitting the variable would select only Mac SBX for a new attempt.

```sh
make release-doctor LINUX_HOST=user@host
make release LINUX_HOST=user@host DECIDED_AT=2026-12-09T17:56:03Z
```

Replace `user@host` with the saved destination. The release asks for confirmation after sealing, before
landing, tagging and publication. On failure, follow the recovery line; product
repairs need a new commit and `SUPERSEDE=1` with the same decision time.

After a release attempt, including a blocked or interrupted attempt, retain and
report `make release-timings` over the whole state root (including superseded
attempts), its `JSON=1` detail, and `make release-status VERSION=v0.15.0`.
The default state root is the clone's Git common directory under `awman-release/`.
No release ledger or verified finish exists for this preparation; publication
phases and cohort p50/p95 remain UNMEASURED. Copy the ledger before abandonment.

## Native fixture correction after the first release attempt

Generation 1 at `0cf412ec` passed hosted CI and all completed artifact checks,
but the Linux KVM offline-session check rejected its repository config:
`agents.auth.refresh.enabled` is process-scoped and global-only. The builtin
session and Docker/Apple smoke fixtures still wrote that setting into the
repository. Move it into each sandbox's private global config; retain auth
mode and the synthetic guest overlay in repository config. The production
configuration restriction is correct and unchanged.

A new `artifact-entrypoints` test loads the actual native fixture configurations
through the candidate's `config get --json` interface, verifies refresh is
false and global, and uses a startup Docker selection so this configuration
check runs on every shipping platform without a live engine. The Docker/Apple
fixture writer is shared with this early check rather than copied into it.
The suite's existing manifest filter includes the new test.

The focused check reproduced the scope rejection before the fixture fix, and
the corrected builtin, Docker and Apple configurations pass. All entrypoint
tests pass against a locally compiled candidate from the same source commit;
format and manifest checks pass. The monitoring environment cannot execute the
hosted ARM64 artifact because its glibc predates the artifact's requirements.
This local verification is not native release evidence: the superseding release
must still build its own exact artifacts and pass every required host check.

The failed generation's logs and timing reports are retained under the private
release state and `target/release-prep-v0.15.0/`. This fixture correction changes
the source commit and therefore requires `SUPERSEDE=1` after the current
controller exits. Preserve `LINUX_HOST` and the original decision timestamp.
