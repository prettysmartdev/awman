# Release timing measurements

## Status

**Real decision-to-verified-publication p50 and p95 are UNMEASURED (n=0).** No
sample has been collected for the current requirement set (`release-current-v4`:
four assets, four mandatory native checks), from production or from a
disposable rehearsal repository. Earlier measurements and ledgers that carried
Docker Sandboxes checks are [legacy](#legacy-measurements) and never count
towards a current percentile.

| Cohort | Requirement set | Qualified samples (n) | p50 | p95 |
|---|---|---:|---|---|
| `production` | `release-current-v4` | 0 | UNMEASURED | UNMEASURED |
| `rehearsal-repo` | `release-current-v4` | 0 | UNMEASURED | UNMEASURED |

No `prepublication` (`REHEARSE=1`) sample has been collected either. What exists
is:

| Evidence | Label | What it can support |
|---|---|---|
| [Historical v0.14.0 release](#historical-reference-v0140-pre-gate-n1) | SOURCE-OBSERVED, n=1 | A reference for where time went on an older path |
| [Fault-world rehearsals](#fault-world-orchestration) | MEASURED harness wall time; ESTIMATED virtual timelines | State-machine behaviour and local orchestration overhead |
| [Critical-path allocation](#estimated-allocation) | ESTIMATED | A planning budget |

None of these is a pass of the publication-time objective. Fault-world runs and
synthetic test traces exercise the timing tooling but never count as real
samples.

The release-reliability changes (bounded exercised admission, the readiness
cache, native staging with blob reuse, durable decision identity,
unacquired-runner classification and the removal of the Docker Sandboxes checks
from the required inventory) have **no measured production effect**: no
authenticated Mac and Linux pair has run the current inventory, so there is no
new decision-to-verified-publication duration, no kit-size before and after, no
upload throughput and no exercise duration. Removing checks does not by itself
show a saving: any estimate of one is ESTIMATED until measured. Their retained fault-world
reports prove orchestration properties only (modelled virtual time, measured
driver overhead) and must never be presented as publication timing or as an
improvement. The next measurement is a normal controller prepublication
rehearsal on the real hosts that retains staging, collection and cleanup
evidence and the actual kit sizes.

Timing figures in this document carry one of four labels. Objectives, sample
thresholds, tolerances and deadlines are rules, not observations.

| Label | Meaning |
|---|---|
| MEASURED | Timed by a clock around the operation, in the environment stated |
| SOURCE-OBSERVED | Read from timestamps or records another system reported, such as the GitHub API |
| ESTIMATED | An allocation, a model, a bound or a virtual-clock value |
| UNMEASURED | No qualifying observation exists |

The objectives are: every successful release under 60 minutes and a nearest-rank
p95 of at most 50 minutes, from the release decision to verified publication,
with a normal path (one release without faults) of at most 45 minutes. They are
ongoing goals. The report prints PASS, MISS or UNMEASURED for each release
against 60 and 45 minutes (45 exactly passes); that is never a percentile.

No current-path baseline exists, so the current critical path and its phase
budget breaches are UNOBSERVED. Collect one before choosing an optimization.

## What one sample measures

A sample starts at the **release decision**, the time the operator passes as
`DECIDED_AT`, taken before routine version, notes and documentation
preparation. It finishes when **anonymous public-byte verification has
succeeded and the receipt is durably written** (the `receipt.created` event).
Re-verifying later never moves the finish. Local cleanup after the receipt is
recorded but is outside the objective.

The decision time is declared by the operator, ideally with
`make release-decide VERSION=vX.Y.Z`, which stores it durably (with its original
spelling) and opens a provisional `preparation` interval that the first
admission closes. It is never reconstructed from the first command or from
admission: without `DECIDED_AT` a release has no decision-to-verification
duration, and a decision first captured at admission is ineligible for
preparation and publication timing.

Hosted jobs GitHub ends without acquiring a runner carry a
`hosted.job.unacquired` event and a source-observed `hosted.job.acquisition-wait`
interval instead of a queue or execution interval. A native result's
`collection_delay_ms` is computed from the host's clock and, when that clock is
behind the controller's, is `unavailable` with the signed offset retained rather
than clamped to zero. Native uploads record bytes, sent bytes, reuse, digest and
transfer wait.

One decision is one sample (a *lineage*). It keeps its clock across any number
of controller *invocations*, resumes and a `SUPERSEDE=1` successor *attempt*.
Failed, blocked, interrupted and superseded attempts stay in the denominators
and never get a verified duration.

### Fields

The report keeps these fields separate. Several overlap, so they must not be
added together.

| Field | Definition |
|---|---|
| `decision_to_verified_ms` | Receipt time minus the decision; only for a verified lineage with valid endpoints. This is the objective. |
| `admission_to_verified_ms` | Receipt time minus the first admission start; verified lineages only |
| `preparation_ms` | Decision to first admission start. Includes any controller bootstrap before admission. |
| `decision_to_first_invocation_ms` | Decision to the first controller start |
| `controller_bootstrap_ms` | First controller start to first admission start |
| `admission_ms` | The first admission (preflight) interval: source admission, then the shared exercised checks. Each exercised check is a `preflight.check` interval inside it; a cache hit is a labelled lookup, not a measured exercise. Doctor runs are not in any ledger. |
| `active_controller_ms` | Time controller processes were alive before the finish, including waiting; not CPU time |
| `full_invocations_ms` | The same, including work after the finish |
| `confirmation_wait_ms` | Time the confirmation prompt was open before the finish |
| `pause_ms` | Gaps between controller invocations before the finish. Hosted work may continue during them. |
| `recovery_ms` | First unsuccessful stop to verified completion |
| `time_to_stop_ms` | Decision to the last stop, for a lineage that did not verify |
| `longest_hosted_chain_ms` | The longest per-asset interval from build dispatch to that asset's inputs being released to host checks |
| `native_tail_ms` | Last asset released to last real-host check finished |
| `images_run_ms` | The `images.yml` run, from creation to end as GitHub reports it (SOURCE-OBSERVED). It runs beside the asset builds and CI, so it overlaps them. |
| `images_tag_check_ms` | Dispatching and awaiting the dry run of `images-tag.yml` before the confirmation |
| `images_tag_ms` | Dispatching and awaiting `images-tag.yml` and reading the tags back |
| `images_verify_ms` | Anonymous verification of the version tags and attestations |

If the controller is killed with no end record, its stop time is unknown:
`active_controller_ms` and `pause_ms` are reported as bounds, not exact values.

## Completeness and eligibility

Each lineage gets an outcome (`verified`, `prepublication`, `failed`,
`blocked`, `interrupted`, `superseded`, `running`, `historical` or `unknown`)
and, separately, a breakdown verdict with reason codes.

- **COMPLETE**: the pinned inventory (four assets, four native kits, the four
  native checks, six sealed files) and every boundary required on the path
  taken are present and closed, retained work links back to its original
  timings, and a loss-free ledger checkpoint follows the finish. The four image
  fields are additive: a missing one never makes a sample INCOMPLETE, and samples
  without images have none. A release that used `WITHOUT_IMAGES` has the point
  event `images.left-out`; the report names the images on the line
  `images left out (WITHOUT_IMAGES)` and in `images_left_out` of the JSON output.
  Building and tagging such an image later (`make release-image`) is not timed.
- **INCOMPLETE**: something required is missing, for example a missing event or
  source timestamp, an unclosed interval, a truncated or failed ledger write,
  lost ledger history, an incomplete host trace, or a pre-schema ledger.
- **INVALID**: the records contradict each other: `span-conflict`,
  `clock-skew`, `clock-discontinuity`, `dependency-order`, `host-capacity`,
  `decision-changed` or `decision-after-admission`.

A successful release can have an INCOMPLETE measurement. Timing never changes a
release result, evidence check, recovery or exit code.

A sample enters a percentile only when **all** of these hold: outcome
`verified`; breakdown COMPLETE; a single decision time no later than admission;
cohort kind `production` or `rehearsal-repo`; condition `cold` or `warm`; the
current requirement set (`release-current-v4`); and no modelled timings.
COMPLETE alone is therefore not enough: a COMPLETE sample with no declared
cold/warm condition is not eligible.

Under `release-current-v4` the active inventory has exactly the four native
checks, with no check dependencies, and no trace may contain a check outside it.
Ledgers recorded under `release-current-v3` or earlier stay historical under
their own requirement set and selection: they are never upgraded, relabelled or
pooled with current samples (see [Legacy measurements](#legacy-measurements)).

A hard-killed invocation leaves the breakdown INCOMPLETE even if a resume goes
on to verify the release. That lineage stays in the verified count and in the
over-hour check, but not in the percentiles.

### Clocks and sources

Durations within one process use that process's monotonic clock. Ordering
across the controller, GitHub and the hosts uses UTC, with a tolerance of 5
seconds; GitHub timestamps have one-second resolution. Skew beyond the tolerance
invalidates the combined breakdown. Each interval records its source:
controller monotonic, controller UTC, GitHub API reported or host reported. A
qualified real sample can contain SOURCE-OBSERVED hosted components.

The ledger detects lost and torn writes. It is not cryptographic proof against
an operator who edits it, and the report covers only the ledgers it is given.

## Critical-path method

The report computes the **observed** longest dependency chain from the decision
to the finish. It is not a prediction of a faster schedule.

1. Work intervals are linked by their real dependencies: the controller's serial
   work; for each asset, dispatch, then the produce job, then the validate job,
   then artifact download and authentication, then release of its inputs; CI
   jobs; for each real-host check, its inputs, the previous occupant of its host
   slot (two per host); then all hosted evidence and the four checks, seal, confirmation, publication, verification and receipt.
2. Parallel work contributes its longest branch. Parallel durations are never
   summed.
3. A wait is not added on top of the work that caused it: the path follows the
   blocking operation, then only the remaining lag. Lags are labelled
   (preparation, queue, observation latency, slot or dependency remainder, seal
   barrier, controller lag, controller pause).
4. Parent intervals are split into their children plus `unattributed` remainders.
5. A start earlier than a required predecessor, beyond the tolerance, is reported
   as a defect, never as negative waiting.

Limits on attribution:

- Compilation and signing are one hosted step. Compile, sign, ABI check and the
  payload fetch inside it are not separated.
- The CI workflow's internal job dependencies are not reconstructed; CI jobs are
  treated as parallel from the CI dispatch, which can under-attribute a chain
  inside CI.
- Hosted queue times are ESTIMATED (dependency release to job start, per job
  and run attempt, shown with ±1 s API resolution on each edge), not GitHub
  scheduler enqueue times. A job a rerun did not re-execute is recorded as
  carried over from its own attempt, and a skipped job claims no time.
- Seal re-authentication is timed in two groups (hosted records, native
  results), not per record.
- The jobs and steps of the image workflows are not imported; only the whole
  `images.yml` run is timed, once per run attempt.
- Host slot accounting identifies a host as the Mac (`local`) or the Linux host
  (`ssh`).
- The confirmation mode is recorded on the `confirm.prompt` interval as
  `data.confirmation_mode`: `interactive` (answered at the prompt), `yes-flag`
  (`YES=1`) or `scripted` (fault world). Confirmation wait differs sharply
  between the first two, so do not compare interactive and `YES=1` releases as
  if they were one population.

## Cohorts, percentiles and acceptance

A strict current cohort is: kind × condition × requirement set × environment
label. Cohorts are never pooled. Historical schema-2 cohorts additionally keep
their original selection.

| Kind | Source | Can publish percentiles |
|---|---|---|
| `production` | `make release` | Yes |
| `rehearsal-repo` | `make release REHEARSAL_REPO=…` | Yes; never evidence about production p95 |
| `prepublication` | `make release REHEARSE=1` | No: it stops before publication |
| `fault-world` | `make release-rehearse` and the test world | No: modelled |
| `unknown` | Unclassifiable records, including pre-schema ledgers | No |

The v0.14.0 figures below are this document's **historical pre-gate** reference.
The tool reports an old ledger as outcome `historical`, kind `unknown`, reason
`legacy-ledger`, with no durations.

Percentiles are nearest rank, `x[ceil(p*N) - 1]` of the sorted eligible
`decision_to_verified_ms` values, with no interpolation. Below 10 eligible
samples p50 and p95 are empty and the status is UNMEASURED. At N=10 the p95 is
the maximum; prefer 20 or more.

A **rollup** combines only the strict cold and warm cohorts of one kind,
requirement set and environment, and lists the cohorts it combined. It needs at
least 3 eligible cold samples before it exposes a p50 or p95. It is where
acceptance is judged. The JSON keeps current `rollups` apart from
`historical_selection_rollups`, which are never merged:

| Check | Rule |
|---|---|
| Sample count | At least 10 eligible, of which at least 3 cold |
| `p95_target` | p95 at most 50 minutes; UNMEASURED if timing uncertainty straddles the limit |
| `under_hour_target` | Every verified release under 60 minutes (exactly 60 misses). Any known miss is MISS, even below 10 samples; a verified lineage with unknown or ineligible timing prevents PASS. |
| `failure_target` | No unresolved failed or blocked lineage, no superseded attempt that had a failure or block, and no failure or block after a verified finish that no later invocation resolved. UNMEASURED while any lineage is still open (running or interrupted) |
| `overall` | PASS only if all of the above pass in a publication cohort; MISS on any known miss; otherwise UNMEASURED |

`percentile_status` PASS means only that percentiles could be published, not
that a target was met. `failure_target` can read PASS in a cohort with no
eligible samples; read `overall`. Report every denominator the output gives:
lineages, attempts, invocations, failed and blocked lineages, recovery, the
share verified within 60 minutes, and each over-hour lineage. Below 10 eligible
samples the share is printed as a fraction marked `n<10`.

When the input is incomplete (`dataset_complete: false`: an unreadable path, or
a damaged ledger from which no lineage could be recovered), statistics of the
readable samples are still shown, but no acceptance target reads PASS. The
JSON output (`--json`) gives input and diagnostic paths relative to the
`--ledger` root, so it can be attached without exposing host paths.

An attempt refused at admission is its own lineage with no frozen Linux
destination. List those refusals beside the rollups.

A lineage that spans requirement sets (for example a decision recorded by an
older helper, or a successor of a legacy attempt) is `mixed/historical` with
reason `mixed-historical-requirements`. It is excluded from current rollups and
percentiles; its decision, original attempt contexts and archived history stay
visible.

## Legacy measurements

Ledgers written before the Docker Sandboxes checks were removed from the
required inventory (event schema 2 under `release-current-v2`/`-v3`, and
pre-schema lines) remain readable and keep their original requirement set and
selection (`mac-only` or `linux-selected`). The current report labels them
historical, never rewrites them, never invents a finish for them and never
counts them in a current cohort, rollup or percentile. Current recorders refuse
to append to a historical or future ledger. Their SBX obligations, hosts and
export timing are printed only for those historical selections. The current
timing wire is event schema 3 and the JSON analysis is schema 2.



## Historical reference: v0.14.0, pre-gate, n=1

**SOURCE-OBSERVED, historical, not a current-path baseline.** v0.14.0 predates
the timing ledger, the recorded decision time and the current real-host
requirements, including the second native kit on two of the assets. These
figures must not be pooled with future samples and cannot establish a
percentile.

### Controller phases

As reported for the v0.14.0 release: admission to finish, with no decision time.
The underlying controller ledger was not re-read for this document.

| Interval | SOURCE-OBSERVED |
|---|---:|
| Admission to finish | 3,535 s |
| `collect` phase | 2,714 s |
| `seal` phase | 342 s |
| `confirm` phase (human wait) | 300 s |
| `verify` phase | 74 s |

By subtraction from these SOURCE-OBSERVED values, the four listed phases account
for 3,430 s of the total; this reference does not break down the other 105 s.

### Hosted runs

Read from the public GitHub Actions run and job APIs for commit
`b3f403b7fe214daef87852f5812ffc765900c74d`, 2026-11-26; one attempt each, all
successful. Queue is each job's `started_at` minus its `created_at`.

| Asset (run ID) | Produce queue / run | Build and sign step | Native kit step | Validate queue / run | Smoke step | Run created to validate end |
|---|---|---|---|---|---|---|
| `awman-macos-arm64` ([45845381866](https://github.com/prettysmartdev/awman/actions/runs/45845381866)) | 4 s / 31m35s | 21m08s | 8m51s | 5m03s / 7m24s | 6m51s | 44m08s |
| `awman-linux-amd64` ([45845365358](https://github.com/prettysmartdev/awman/actions/runs/45845365358)) | 3 s / 18m33s | 11m52s | 5m36s | 3 s / 6m39s | 5m59s | 25m20s |
| `awman-windows-amd64.exe` ([45845390884](https://github.com/prettysmartdev/awman/actions/runs/45845390884)) | 2 s / 12m39s | 11m10s | none | 3 s / 8m17s | 7m29s | 21m03s |
| `awman-linux-arm64` ([45845374088](https://github.com/prettysmartdev/awman/actions/runs/45845374088)) | 5 s / 7m34s | 6m41s | none | 6 s / 3m52s | 3m32s | 11m39s |

All values in the table are SOURCE-OBSERVED at one-second resolution. The
longest hosted asset chain was macOS produce, then validate.

The CI gate ([45845357683](https://github.com/prettysmartdev/awman/actions/runs/45845357683))
took 13m34s (SOURCE-OBSERVED). By timestamps alone, its latest chain was `Plan`
(1m07s), `Build linux-x64-default` (6m52s), `Test component on linux-x64`
(4m07s) and `gate` (1m11s), all SOURCE-OBSERVED; the job API does not give the dependency graph, so
this chain is inferred.

The hosted runs and the controller phases come from different records and have
not been joined into one critical path. Real-host check time cannot be read from
the `native` phase: those checks overlap `collect`.

## Estimated allocation

The reviewed designs allocate the following cold, prepared-environment critical
path. Independent hosted asset work and checks on different hosts overlap;
parallel durations contribute their maximum, not their sum. The allocations
total 55.5 minutes, leaving 4.5 minutes under the 60-minute objective. All
values in this table are **ESTIMATED**.

| Critical-path phase | ESTIMATED allocation |
|---|---:|
| Decision, version/notes/docs preparation and routine review | 8 min |
| Controller bootstrap | 3 min |
| Preflight, service probes and required pinned-input downloads | 2.5 min |
| Dispatch and cumulative critical-path queue waits | 4 min |
| Longest parallel hosted chain: cold asset and kit builds (two kits for two assets), signing, smoke and transfer | 20 min |
| Native tail extending past the hosted chain, including SSH and result collection | 10 min |
| Seal and draft reconciliation | 3 min |
| Routine operator confirmation | 2 min |
| Land, tag and publish | 1 min |
| Anonymous download and verification | 2 min |
| **ESTIMATED total** | **55.5 min** |

The default agent images are not in this allocation. The `images.yml` run
overlaps the hosted chain, but two runs of `images-tag.yml` extend the critical
path: the dry run between the seal and the confirmation, and the tagging run
between the Git tag and publication. Each starts a runner and builds its tool.

| Critical-path addition | Value |
|---|---:|
| Dry run of `images-tag.yml` (`images_tag_check_ms`) | UNMEASURED; ESTIMATED 2 min |
| Tagging run and read-back (`images_tag_ms`) | UNMEASURED; ESTIMATED 2 min |

With both, the path is ESTIMATED at 59.5 minutes, which leaves half a minute
under the 60-minute objective. The targets are unchanged.

The one historical observation does not support the 20-minute hosted allocation:
the v0.14.0 macOS chain took 44m08s (SOURCE-OBSERVED) with only one native kit.
Treat the allocation as unvalidated.

The checks on real hosts are ESTIMATED at about 12 minutes per host from the
moment its asset arrives (two at a time per host; Apple and Docker about 2 to 4
minutes each). They can start before the slowest hosted item finishes, so
the allocation adds 4 ESTIMATED minutes to the critical native tail. Their
enforced deadlines (780 seconds per Apple or Docker check at the controller; see
[release.md](release.md#scheduling-and-deadlines)) are configured ceilings, not
durations: slow checks can miss the hour while still passing.

The design's transient CI recovery target is at most 8 additional minutes
(ESTIMATED), including queue time; with the smaller margin such a recovery, or a
lost long build, can push the run past 60 minutes. The 55.5-minute allocation is
neither p50 nor p95.

### Allocation against the targets

The 55.5-minute allocation fits under 60 minutes but exceeds the 45-minute
normal-path target by 10.5 minutes and the 50-minute p95 limit by 5.5 minutes.
A release that took exactly this allocation would miss both. The column below is
what the phases would have to fit in to reach 45 minutes. It is a goal for
choosing work, also **ESTIMATED**: nothing shows that any line is achievable.

| Critical-path phase | ESTIMATED current allocation | ESTIMATED 45-minute budget |
|---|---:|---:|
| Preparation and routine review | 8 min | 6 min |
| Controller bootstrap | 3 min | 2 min |
| Preflight, probes and pinned inputs | 2.5 min | 2.5 min |
| Dispatch and queue waits | 4 min | 3 min |
| Longest hosted chain | 20 min | 18 min |
| Native tail | 10 min | 7 min |
| Seal and draft reconciliation | 3 min | 2.5 min |
| Operator confirmation | 2 min | 1 min |
| Land, tag and publish | 1 min | 1 min |
| Anonymous download and verification | 2 min | 2 min |
| **Total** | **55.5 min** | **45 min** |

The 5 minutes between 45 and the p95 limit are the whole margin for variance and
recovery. They do not cover the 8-minute CI recovery estimate, or one upload that
runs to its 900 s deadline. In the fault world (ESTIMATED virtual clock) such a
stalled upload took a modelled 29.3-minute run to 46.3 minutes.

## Fault-world orchestration

`cargo xtask release rehearse --repeat 10 --scenario <name>` drives the
production release state machine against a directory standing in for GitHub,
fake source, tools and hosts, and a virtual clock. Driver wall time is MEASURED:
monotonic time spent in the harness after world setup while invoking the driver,
excluding Cargo startup, report writing, GitHub and runner work, real SSH and
native work, host recovery and human pauses. Resume driver wall time covers only
the resumed invocations. The virtual critical path is ESTIMATED: it comes from
scripted durations. These runs were made in one Linux container, before the
Apple Containers and Docker smokes and the timing ledger were added. They
do not measure release latency. Percentiles are nearest rank over the stated
runs.

| Rehearsal | Runs | MEASURED driver wall p50 / p95 | MEASURED resume driver wall p50 / p95 | ESTIMATED virtual critical path p50 / p95 | Result |
|---|---:|---:|---:|---:|---|
| Clean | 10 | 2,070 / 2,219 ms | n/a | 24.2 / 37.5 min | Passed |
| Transient CI infrastructure failure | 10 | 2,116 / 2,239 ms | n/a; retry is inside the same invocation | 26.0 / 37.5 min | Passed; one failed-job rerun, no extra release-build dispatch. ESTIMATED (modelled) retry wait per run: 12.2 / 13.5 min |
| Linux host unavailable at preflight | 10 | 23 / 26 ms | n/a; preflight refuses before starting work | 0 / 0 min | Passed; no push, claim or dispatch |
| Linux host lost during native work | 10 | 3,355 / 3,442 ms | 1,470 / 1,484 ms | 28.7 / 41.2 min | Passed; completed Mac result retained |
| Interrupted Mac native work | 10 | 3,389 / 3,515 ms | 1,497 / 1,510 ms | 28.8 / 42.5 min | Passed; orphan stopped and hosted/Linux work retained |
| Promotion retry after tag creation | 10 | 3,299 / 3,445 ms | 1,280 / 1,291 ms | 24.2 / 37.5 min | Passed; no CI/build/native rerun and tag retained |

The transient CI model includes a recovery attempt in its virtual critical path;
its additional virtual duration is the second CI attempt's scripted queue plus
run time (`recovery_modelled_minutes`). The ESTIMATED 12.2 / 13.5 minute figures
exceed the ESTIMATED 8-minute recovery allocation. This is a modelled miss, not a real
timing result: the fake runner models one CI attempt duration rather than
individual failed jobs. The recovery target stays open until real hosted retry
samples exist. Real time to restore a host, rerun a native check or complete
hosted work is UNMEASURED.

Each stopped invocation reported exactly two formatted lines: one primary error
and one recovery instruction. Rehearsals also compare the annotated tag target,
seal message and release asset names, sizes and digests across invocations; the
tag remained at the validated commit and the sealed asset identity did not
change. These assertions do not establish external byte identity; the real
release verification must read the published asset hashes back and bind them to
the seal and tag.

The suite also contains runtime-smoke scenarios (names starting `runtime-`). One
`make release-rehearse REPEAT=1` run in a Linux arm64 container passed all 70
scenarios then registered (MEASURED count), one run each. That is behavioural
evidence only: single runs are not a distribution, and the fake Apple and
Docker results complete immediately. A later run of the current inventory passed
all 50 fault-world scenarios once each; its virtual durations are modelled and
are not publication timing.

## Collecting real samples

These steps run real hosted workflows and real hosts. `REHEARSAL_REPO` and
production runs also publish. They need a maintainer, the prepared release Mac
and Linux host ([prerequisites](release.md#prerequisites-the-prepared-environment)),
and, for a disposable repository, explicit authorization. Finish one-time
workflow, fixture and host setup before a sample starts; do not repair pins or
workflow configuration inside one.

### How many

Collect each row separately. "Cold" counts are part of the total.

| Track | Samples | Of which cold | Gives p50/p95 |
|---|---|---|---|
| `REHEARSE=1` (prepublication) | at least 10, prefer 20 | at least 3 | No; profiling only |
| `REHEARSAL_REPO` (rehearsal-repo) | at least 10, prefer 20 | at least 3 | Yes, for the disposable repository |
| Production releases | as released, same thresholds | at least 3 | Yes; the only production evidence |

Aim for the stated number of *eligible* samples: incomplete and failed runs do
not count towards it, and are not discarded.

Collect the first prepublication sample and read its reasons before collecting
more. The ledger has been exercised against synthetic and fault-world traces
only, so a real run reporting COMPLETE has not yet been demonstrated.

### 1. Prepare once per clone

Run everything from the Mac. Keep the archive private and outside the checkout.

```sh
STATE="${AWMAN_RELEASE_STATE:-$(git rev-parse --path-format=absolute --git-common-dir)/awman-release}"
ARCHIVE="$HOME/awman-release-timing"
mkdir -p -m 700 "$ARCHIVE/samples"
```

The Linux host is the explicit `LINUX_HOST` or the saved value; both give the
same four checks ([rules](release.md#linux-host-and-resume)). Keep the same host
for a series and pass the same `LINUX_HOST` (or none) on every invocation of a
sample.

```sh
git config --local awman.release.linuxHost user@linux-host
```

### 2. Declare the condition before every sample

The condition and environment label are read when a new attempt is admitted and
frozen with it. Rewrite the file before **each** sample; a stale file mislabels
the next one.

```sh
cat > "$ARCHIVE/context.json" <<'EOF'
{
  "environment_id": "mac1-kvm1",
  "condition": "cold",
  "evidence": {
    "linux_fixture_cache": "absent before this sample; how it was checked",
    "runtime_images_and_templates": "state on each host; how it was checked",
    "operator_notes": "runner, network, confirmation mode, anything that differs"
  }
}
EOF
git config --local awman.release.timingContext "$ARCHIVE/context.json"
```

- `condition` is `cold`, `warm` or `mixed`. `cold` or `warm` without non-empty
  `evidence`, a missing or unreadable file, or any other value is recorded as
  `unknown`. Only `cold` and `warm` qualify.
- **Cold**: a prepared host on which the reusable fixtures, images and templates
  are absent or reset. **Warm**: they were already present and verified. Anything
  between is `mixed`. Cache-free hosted compilation does not make a host cold.
  Never prune or reset anything the release does not own just to make a cold run.
- The tool does not detect runtime image or template state: this is the
  operator's declaration.
- `environment_id` is up to 64 letters, digits, `-`, `_` or `.`. Keep it the same
  for runs to be compared, and change it when hosts, repository, policy, runners
  or network change.
- A recovered run keeps its original condition.

### 3. Start the clock at the decision

Take the time when you decide to release, **before** preparing the version,
notes or documentation. Pass the same value to every invocation of that sample,
including resumes and `SUPERSEDE=1`. The value present when the attempt is
pinned is kept; omitting it then cannot be repaired by a later resume, and a
`SUPERSEDE=1` with a different value makes the lineage INVALID.

```sh
DECIDED_AT=$(date -u +%Y-%m-%dT%H:%M:%SZ)   # write it down with the sample
make release-decide VERSION=vX.Y.Z DECIDED_AT="$DECIDED_AT"   # durable; add REHEARSE=1 or REHEARSAL_REPO=... for those tracks
```

### 4a. Prepublication sample (`REHEARSE=1`)

Each sample needs a **new commit** (or version). Abandoning a rehearsal and
rerunning the same commit adopts the earlier hosted runs and CI evidence, so it
does not measure the build again. An empty commit on a throwaway branch that
contains `origin/main` is enough.

```sh
git commit --allow-empty -m "release timing sample"
make release REHEARSE=1 DECIDED_AT="$DECIDED_AT"
make release-status VERSION=vX.Y.Z REHEARSE=1
```

After a stop, rerun the same command with the same `DECIDED_AT`. When the sample
is over, whether it succeeded or not, **archive it before abandoning**:
`release-abandon` deletes the attempt directory and its ledger.

```sh
SAMPLE="$ARCHIVE/samples/pre-01"        # a new name per sample
mkdir -p "$SAMPLE"
cp -R "$STATE/rehearsal-vX.Y.Z" "$STATE/timing-invocations" "$SAMPLE/"
make release-abandon VERSION=vX.Y.Z REHEARSE=1
```

Archive every attempt this way: invocation records left behind without their
attempt ledger are reported as separate, unattached samples. If the sample used
`SUPERSEDE=1`, also copy the matching
`"$STATE"/superseded-vX.Y.Z-*` directories. Do not name archive directories
`src`, `assets`, `kits` or `fixtures`: the report does not search them.

A rehearsal skips confirm, land, tag, publish and verify. Label every figure from
it **prepublication**; it never has a decision-to-verification duration. Its
elapsed time from the decision to the end of the rehearsal is the report's
critical-path total. Its image run builds and tests but does not push, and
its dry run of `images-tag.yml` checks no digest.

### 4b. Disposable-repository sample (`REHEARSAL_REPO`)

This runs the complete path, including publication under
`rehearsal-vX.Y.Z-<nonce>` tags, and is a remote write that a maintainer must
authorize. Never substitute the production repository.

One-time setup, outside any sample: create the disposable repository, push a copy
of the source with `release.yml`, `ci.yml`, `images.yml`, `images-tag.yml` and the fixture pins active on its
default branch, clone it on the Mac, repeat steps 1 and 2 in that clone (its Git
config and state are separate), and authorize it:

```sh
git config --local awman.release.rehearsalRepos <owner/repo>
```

For each sample, take `DECIDED_AT`, then prepare and commit a **new version**
(`Cargo.toml`, `Cargo.lock`, `docs/releases/vX.Y.Z.md`) on `main` or
`release/vX.Y.Z`. Attempt state is keyed by version, and a tagged attempt cannot
be abandoned, so a version gives one sample.

```sh
make release REHEARSAL_REPO=<owner/repo> DECIDED_AT="$DECIDED_AT"
make release-status VERSION=vX.Y.Z REHEARSAL_REPO=<owner/repo>

SAMPLE="$ARCHIVE/samples/repo-01"
mkdir -p "$SAMPLE"
cp -R "$STATE/disposable-vX.Y.Z" "$STATE/timing-invocations" "$SAMPLE/"
```

If a run stops and you abandon or supersede it, archive it first, as in step 4a.
The image run of a disposable repository pushes nothing, so the sample has no
image push, tagging or image verification time; disclose that.

Answer the confirmation prompt as you would in production, or use `YES=1`
throughout and say so: with `YES=1` the sample contains no human wait. Do not mix
the two under one `environment_id`. Disclose how the disposable repository's
policy, runner capacity and network differ from production.

### 4c. Production samples

A real release is a sample when step 2 is configured and `make release` is given
`DECIDED_AT`. Archive `"$STATE/vX.Y.Z"` and `timing-invocations` the same way.

### 5. Report

```sh
make release-timings LEDGER="$ARCHIVE/samples"
make -s release-timings LEDGER="$ARCHIVE/samples" JSON=1 > "$ARCHIVE/report.json"

# several locations at once
cargo xtask release timings --ledger "$ARCHIVE/samples" --ledger /other/state-or-ledger
```

The text output lists each sample and the strict cohorts. **Rollups and
the acceptance verdicts for them are only in the JSON** (`rollups`, with
`historical_selection_rollups` kept apart);
per-job, kit, check, seal, queue and recovery detail is in
`samples[].components`. Keep the command output, the JSON report, GitHub run IDs,
seal and receipt digests, and notes on pauses and faults with the archive. Keep
every attempt in the dataset: failed, blocked, incomplete and over-hour runs are
part of the result. The JSON contains local file paths; review it before sharing.

### 6. Record the results here

Replace UNMEASURED in [Status](#status) only from a rollup with at least 10
eligible samples and 3 cold ones. Record the archive date, source revisions,
environment, n, cold and warm counts, p50, p95, maximum, all denominators,
over-hour lineages and the three target verdicts. Keep `prepublication` figures
in their own table, labelled as such.

### Real-host check record

Per-check times come from the `check` intervals in the report; the `started` and
`finished` fields of each native `result.json` corroborate
them. Confirm after each sample that no owned object remains on either host.

| Check | Cold wall time | Warm wall time | Samples |
|---|---|---|---:|
| `native.macos-arm64` | UNMEASURED | UNMEASURED | 0 |
| `native.macos-arm64-apple` | UNMEASURED | UNMEASURED | 0 |
| `native.linux-x64` | UNMEASURED | UNMEASURED | 0 |
| `native.linux-x64-docker` | UNMEASURED | UNMEASURED | 0 |
| Other admission exercises: `mac.apple.lifecycle`, `linux.kvm.access` | UNMEASURED | UNMEASURED | 0 |
| Native staging: kit and asset upload bytes, sent bytes and wait, cache reuse, collection delay | UNMEASURED | UNMEASURED | 0 |
| Kit archive bytes before and after the minimal-kit change (v0.15.0 reference ~486 MB) | UNMEASURED | UNMEASURED | 0 |
| Upload of the largest asset, against the 900 s deadline | UNMEASURED | UNMEASURED | 0 |
| Added time after the hosted chain | UNMEASURED | UNMEASURED | 0 |
| Added hosted time for the two extra kits | UNMEASURED | UNMEASURED | 0 |
| Default agent images: `images.yml` run, tagging dry run, tagging, anonymous verification | UNMEASURED | UNMEASURED | 0 |

## Optimization backlog

Optimizations are chosen from measured savings. None of these is implemented or
assumed; each needs comparable before-and-after samples, including failures and
over-hour runs, and a review.

| Measure first | Evidence required | Decision it unlocks |
|---|---|---|
| Both produce-to-validate chains, especially macOS and Linux amd64 | Complete-path job and step timings, queues, both kits' costs, payload fetch and verify, runner install, signing, kit pack, attestation and checkpoint transfers, split by cold/warm | Which part is the actual bottleneck; the historical macOS dominance is not assumed |
| Repeated compilation in produce, runner install and kit generation | Cargo timings for each invocation with identical pinned compiler, features and targets; byte and provenance comparison | Whether compatible intermediate output can be reused. Any dependency cache needs a release and security-spec trust review, trusted-input scoping and exact final-byte attestation. |
| Validate queue time against execution | Per-job source timestamps, runner labels and congestion, checkpoint and rerun histories | Same-job validation or another queue reduction, only after measured savings, keeping independent exact-byte provenance, smoke and durable reruns |
| Host tail for the four native checks | Input release, every fixture, kit and asset transfer, slot waits, readiness, run and cleanup | Transfer reuse or scheduling changes that keep host capacity, ownership, cleanup, recovery and all four mandatory checks |
| Seal and finalization | Evidence rechecks, six local hashes, draft API calls, each upload and readback with method and bytes, anonymous download, hash and attestation | Whether compute, API or transfer dominates before deduplicating or overlapping work; any change needs lost-response, partial-upload, conflict and resume proof |
| Confirmation and preparation | Declared decision, first admission, prompt open and answer, pauses, interactive or `YES=1` | Better preparation and visibility, without removing the publication decision or excluding human wait from the objective |

## Residual risks and limits

- The current path has no timed real GitHub dispatch, artifact or attestation
  transfer, draft upload, anonymous download, Mac boot, SSH transport, Linux KVM
  boot, Apple Containers or Docker check, or operator confirmation. The
  v0.14.0 reference covers an older path.
- `make release REHEARSE=1` stops before publication and cannot produce an
  end-to-end sample. `REHEARSAL_REPO` can, but has been exercised only against
  the fault world: real timing is UNMEASURED (n=0).
- Coverage moved out of the release blocking path includes native guest `boot`,
  `exec`, `import`, `network`, `builder`, `strategy` and test-build `upgrade`
  checks; the broader Linux unit, component, boundary and xtask suites (including
  the Linux builtin unit archive); builtin unit suites on the Mac; Apple
  Containers boundary checks; Linux executable-replacement checks; and artifact
  dependency scan, upgrade-policy and size checks. These remain diagnostic,
  scheduled or on-demand coverage as defined by the release design, so
  regressions in them can be detected later.
- Blocking security and isolation evidence remains the hosted
  `component-security`, `component-parity-builtin` and `boundary-offline` checks,
  the release contract, the exact-asset switch smoke, native
  offline session boot on the shipped Mac and Linux assets, and the mount and
  ownership audits of the Apple Containers and Docker smokes. This preserves
  the agent-host isolation requirement; it does not replace the moved per-agent
  guest strategy coverage or the runtime boundary suites.
- Host-loss and interruption tests use fake hosts and a virtual clock. They check
  retained work and recovery decisions, not real supervisor cleanup, process
  containment or SSH reconnection.
- Fault-world figures come from ten runs per scenario on one Linux container.
  They describe code-path overhead and retry logic only, and are not confidence
  bounds.
