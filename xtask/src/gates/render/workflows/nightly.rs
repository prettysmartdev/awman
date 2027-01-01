//! Renders `.github/workflows/nightly.yml`: everything too slow or random for
//! the PR path. The full gate is `ci.yml`
//! called with `gate: nightly`, so nightly runs the same build and test jobs.

use super::pieces::*;
use crate::manifest::Manifest;
use anyhow::{Context, Result};

fn tpl(text: &str, pairs: &[(&str, &str)]) -> String {
    let mut out = text.to_owned();
    for (k, v) in pairs {
        out = out.replace(&format!("@@{k}@@"), v);
    }
    assert!(!out.contains("@@"), "unreplaced placeholder in template");
    out
}

const TOP: &str = r####"on:
  schedule:
    - cron: "23 3 * * *"
  workflow_dispatch:

# Read-only by default. Write scopes are granted per job, and only to jobs that
# cannot be reached from a pull request.
permissions:
  contents: read

# Nightly never cancels a run in progress: a half-finished hunt is no evidence.
concurrency:
  group: nightly-${{ github.workflow }}-${{ github.run_id }}
  cancel-in-progress: false

env:
  CARGO_TERM_COLOR: always
  CARGO_INCREMENTAL: "0"
  RUST_BACKTRACE: "1"

defaults:
  run:
    shell: bash

jobs:
"####;

const HEAD: &str = r####"  full:
    name: Full hosted gate
    uses: ./.github/workflows/ci.yml
    with:
      gate: nightly
    permissions:
      contents: read
      actions: read
      pull-requests: read

@@FLAKE_ARCHIVE@@
  flake-repeat:
    name: Flake repetition ${{ matrix.run }} (shuffled, under CPU contention)
    needs: flake-archive
    if: >-
      ${{ !cancelled() && needs.flake-archive.result == 'success' &&
          needs.flake-archive.outputs.archive_sha256 != '' &&
          needs.flake-archive.outputs.expected_sha256 != '' &&
          needs.flake-archive.outputs.binary_sha256 != '' }}
    runs-on: @@RUNS_ON@@
    timeout-minutes: 60
    strategy:
      fail-fast: false
      matrix:
        run: [1, 2, 3, 4, 5]
    services:
      registry:
        image: registry:2.8.3
        ports:
          - 5000:5000
    steps:
@@CHECKOUT@@
@@RUST@@
      - name: Install the pinned test runner and explicit boundary resources
        run: |
          cargo xtask test install-runner
          sudo apt-get update
          sudo apt-get install -y --no-install-recommends stress-ng openssh-server
          cargo xtask fixtures fetch --tier boundary
          cargo xtask ci sweep --init
      - name: Reuse the independent exact test archive for every repetition
        uses: @@DOWNLOAD@@
        with:
          name: test-archive-nightly-flake-linux-x64-default
          path: archive
      - name: Verify the downloaded archive
        env:
          ARCHIVE_SHA256: ${{ needs.flake-archive.outputs.archive_sha256 }}
          EXPECTED_SHA256: ${{ needs.flake-archive.outputs.expected_sha256 }}
          BINARY_SHA256: ${{ needs.flake-archive.outputs.binary_sha256 }}
        run: |
          cargo xtask ci digest verify --file archive/digests.json \
            --expect "archive=$ARCHIVE_SHA256" \
            --expect "expected=$EXPECTED_SHA256" \
            --expect "binary=$BINARY_SHA256"
      - name: Run every hosted tier once with a recorded shuffle seed under contention
        env:
          REPETITION: ${{ matrix.run }}
          AWMAN_TEST_HOST_RESOURCES: docker=unix:///var/run/docker.sock,local-registry=127.0.0.1:5000,git-transports,offline
        run: |
          stress-ng --cpu "$(nproc)" --cpu-load 90 --timeout 55m --quiet &
          stress_pid=$!
          cleanup() { kill "$stress_pid" 2>/dev/null || true; wait "$stress_pid" 2>/dev/null || true; }
          trap cleanup EXIT
          mkdir -p "flake/run$REPETITION"
          seed="$(od -An -N4 -tu4 /dev/urandom | tr -d ' ')"
          echo "run $REPETITION seed $seed" | tee "flake/run$REPETITION/seed.txt"
          bash tools/ci-test-home.sh cargo xtask test run --tier unit --tier component --tier boundary \
            --build linux-x64-default --archive archive/test-archive-linux-x64-default.tar.zst \
            --shuffle-seed "$seed" --evidence-dir "flake/run$REPETITION"
      - name: Sweep owned resources
        if: ${{ always() }}
        run: cargo xtask ci sweep
      - name: Record setup failures even if no test invocation started
        if: ${{ always() }}
        env:
          REPETITION: ${{ matrix.run }}
          RESULT: ${{ job.status }}
        run: |
          mkdir -p "flake/run$REPETITION"
          printf 'source=%s\nrun=%s\nattempt=%s\nrepetition=%s\njob_status=%s\n' \
            "$GITHUB_SHA" "$GITHUB_RUN_ID" "$GITHUB_RUN_ATTEMPT" "$REPETITION" "$RESULT" \
            > "flake/run$REPETITION/preparation.txt"
      - name: Retain every repetition including incomplete and blocked evidence
        if: ${{ always() }}
        uses: @@UPLOAD@@
        with:
          name: flake-repetition-${{ matrix.run }}-${{ github.sha }}
          path: flake
          if-no-files-found: error
          retention-days: 30

  flake-hunt:
    name: Flake hunt (all five complete repetitions)
    needs: flake-repeat
    if: ${{ always() }}
    runs-on: @@RUNS_ON@@
    timeout-minutes: 10
    permissions:
      contents: read
      issues: write
    steps:
@@CHECKOUT@@
@@RUST@@
      - name: Download all repetition evidence
        uses: @@DOWNLOAD@@
        with:
          pattern: flake-repetition-*-${{ github.sha }}
          path: flake
          merge-multiple: true
      - name: Report raw failures and require five complete inventories
        id: report
        if: ${{ always() }}
        run: cargo xtask ci flake-report --in flake --out flake/report.md --runs 5 >> "$GITHUB_STEP_SUMMARY"
      - name: Require every stress job to have succeeded
        if: ${{ always() }}
        env:
          REPEATED_RESULT: ${{ needs.flake-repeat.result }}
        run: test "$REPEATED_RESULT" = success
      - name: Open an issue with the failure record
        if: ${{ failure() && steps.report.outcome == 'failure' && github.ref == 'refs/heads/main' }}
        env:
          GH_TOKEN: ${{ github.token }}
        run: |
          gh issue create --repo "$GITHUB_REPOSITORY" \
            --title "Nightly flake hunt: incomplete or failing tests ($(date -u +%F))" \
            --label flaky-test \
            --body-file flake/report.md
      - name: Upload the flake evidence and failure records
        if: ${{ always() }}
        uses: @@UPLOAD@@
        with:
          name: flake-hunt-${{ github.sha }}
          path: flake
          if-no-files-found: error
          retention-days: 30

  seeded-defects:
    name: Seeded defects (each must turn its cell red)
    runs-on: @@RUNS_ON@@
    timeout-minutes: 45
    steps:
@@CHECKOUT@@
@@RUST@@
      - name: Install the pinned test runner
        run: cargo xtask test install-runner
      - name: Pipeline faults (missing target, renamed job, skipped hardware)
        run: cargo xtask ci seeded-defects pipeline
      - name: Source defects (ci/seeded-defects/<layer>/*.patch)
        run: cargo xtask ci seeded-defects source --dir ci/seeded-defects --report seeded-defects.md
      - name: Report
        if: ${{ always() }}
        run: cat seeded-defects.md >> "$GITHUB_STEP_SUMMARY" || true
      - name: Retain baseline, per-patch JUnit and compiler diagnostics
        if: ${{ always() }}
        uses: @@UPLOAD@@
        with:
          name: seeded-defects-${{ github.run_id }}-${{ github.run_attempt }}
          path: |
            seeded-defects.md
            seeded-defects.evidence/
          if-no-files-found: error
          retention-days: 30

  mutation-plan:
    name: Plan the complete daily mutation sample
    runs-on: @@RUNS_ON@@
    timeout-minutes: 20
    permissions:
      contents: read
      actions: read
    steps:
@@CHECKOUT@@
@@RUST@@
      - name: Install pinned mutation tool
        run: |
          cargo xtask ci install-tool cargo-mutants
          echo "$PWD/target/xtask-tools" >> "$GITHUB_PATH"
      - name: Freeze the daily sample once for all partitions
        env:
          GH_TOKEN: ${{ github.token }}
        run: |
          created_at="$(gh api "repos/$GITHUB_REPOSITORY/actions/runs/$GITHUB_RUN_ID" --jq '.created_at')"
          [[ "$created_at" =~ ^[0-9]{4}-[0-9]{2}-[0-9]{2}T[0-9]{2}:[0-9]{2}:[0-9]{2}Z$ ]]
          printf '%s\n' "$created_at" > mutation-created-at.txt
          day="$(date -u --date="$created_at" +%j)"
          shards=40
          shard=$(( 10#$day % shards ))
          cargo mutants --package awman --file 'src/data/**/*.rs' --file 'src/command/**/*.rs' \
            --shard "$shard/$shards" --list --json > daily-mutants.json
          cargo xtask ci mutation plan --inventory daily-mutants.json --daily-shard "$shard" --out mutation-plan.json
      - name: Retain the exact sample and source
        uses: @@UPLOAD@@
        with:
          name: mutation-plan-${{ github.sha }}
          path: |
            mutation-plan.json
            mutation-created-at.txt
          if-no-files-found: error
          retention-days: 30

  mutation-partition:
    name: Mutation partition ${{ matrix.partition }}
    if: ${{ always() && !cancelled() && needs.mutation-plan.result == 'success' }}
    needs: [mutation-plan, coverage]
    runs-on: @@RUNS_ON@@
    timeout-minutes: 60
    strategy:
      fail-fast: false
      matrix:
        partition: @@MUTATION_PARTITIONS@@
    steps:
@@CHECKOUT@@
@@RUST@@
      - name: Install the pinned test runner and cargo-mutants
        run: |
          cargo xtask test install-runner
          cargo xtask ci install-tool cargo-mutants
          echo "$PWD/target/xtask-tools" >> "$GITHUB_PATH"
      - name: Download the frozen sample
        uses: @@DOWNLOAD@@
        with:
          name: mutation-plan-${{ github.sha }}
          path: mutation-plan
      - name: Select this partition without dropping or repeating a mutant
        id: partition
        env:
          PARTITION: ${{ matrix.partition }}
        run: |
          mkdir -p mutants
          cargo xtask ci mutation partition --plan mutation-plan/mutation-plan.json \
            --partition "$PARTITION" --out mutants/expected.json >> "$GITHUB_OUTPUT"
      - name: Mutate this part of the unchanged daily sample
        env:
          # Keep each worker to one compiler. cargo-mutants' shared jobserver
          # overrides this Cargo limit unless disabled explicitly below.
          CARGO_BUILD_JOBS: "1"
          SHARD: ${{ steps.partition.outputs.shard }}
        run: |
          echo "mutation partition $SHARD" | tee -a "$GITHUB_STEP_SUMMARY"
          status=0
          bash ci/diagnostic-run.sh mutants/runner-telemetry.log cargo mutants --package awman --test-tool nextest \
            --file 'src/data/**/*.rs' --file 'src/command/**/*.rs' \
            --shard "$SHARD" --jobs 2 --jobserver=false --minimum-test-timeout 60 --output mutants || status=$?
          # Exit 2 means some mutants survived: that is the finding, not a failure to run.
          if [ "$status" -ne 0 ] && [ "$status" -ne 2 ]; then exit "$status"; fi
          cargo xtask ci mutation check --expected mutants/expected.json --results mutants/mutants.out
      - name: Surviving mutants
        if: ${{ always() }}
        run: |
          if [ -f mutants/mutants.out/missed.txt ]; then
            { echo '### Surviving mutants'; echo; echo '```'; head -n 200 mutants/mutants.out/missed.txt; echo '```'; } >> "$GITHUB_STEP_SUMMARY"
          fi
      - name: Upload mutation results
        if: ${{ always() }}
        uses: @@UPLOAD@@
        with:
          name: mutation-${{ github.sha }}-partition-${{ matrix.partition }}
          path: mutants
          if-no-files-found: error
          retention-days: 30

  mutation:
    name: Mutation testing (Layer 0 and Layer 2, sampled)
    if: ${{ always() }}
    needs: [mutation-plan, mutation-partition]
    runs-on: @@RUNS_ON@@
    timeout-minutes: 10
    steps:
@@CHECKOUT@@
@@RUST@@
      - name: Download the frozen sample
        uses: @@DOWNLOAD@@
        with:
          name: mutation-plan-${{ github.sha }}
          path: mutation-plan
      - name: Download every partition including partial findings
        uses: @@DOWNLOAD@@
        with:
          pattern: mutation-${{ github.sha }}-partition-*
          path: mutation-parts
      - name: Reconcile the complete daily sample
        env:
          PARTITIONS_RESULT: ${{ needs.mutation-partition.result }}
        run: |
          cargo xtask ci mutation reconcile --plan mutation-plan/mutation-plan.json --dir mutation-parts --out mutation-report.md
          cat mutation-report.md >> "$GITHUB_STEP_SUMMARY"
          test "$PARTITIONS_RESULT" = success
      - name: Retain the complete outcome inventory and sample plan
        if: ${{ always() }}
        uses: @@UPLOAD@@
        with:
          name: mutation-${{ github.sha }}
          path: |
            mutation-report.md
            mutation-plan/mutation-plan.json
            mutation-parts/**/mutants.out/outcomes.json
          if-no-files-found: error
          retention-days: 30

  coverage:
    name: Coverage per layer (diagnostic)
    needs: artifact-linux-x64-release
    if: ${{ always() && needs.artifact-linux-x64-release.outputs.coverage_artifact != '' }}
    permissions:
      contents: read
      actions: read
    runs-on: @@RUNS_ON@@
    timeout-minutes: 90
    services:
      registry:
        image: registry:2.8.3
        ports:
          - 5000:5000
    steps:
@@CHECKOUT@@
@@RUST@@
      - name: Download the same-run shipping executable
        uses: @@DOWNLOAD@@
        with:
          name: ${{ needs.artifact-linux-x64-release.outputs.coverage_artifact }}
          path: target/coverage-shipping-input
      - name: Verify shipping bytes and source before use
        env:
          BINARY_SHA256: ${{ needs.artifact-linux-x64-release.outputs.coverage_binary_sha256 }}
          PROVENANCE_SHA256: ${{ needs.artifact-linux-x64-release.outputs.coverage_provenance_sha256 }}
        run: |
          cargo xtask ci coverage-shipping --dir target/coverage-shipping-input --binary-sha256 "$BINARY_SHA256" --provenance-sha256 "$PROVENANCE_SHA256" >> "$GITHUB_ENV"
          chmod u+x target/coverage-shipping-input/awman
      - name: Find the existing successful main image fixtures
        id: images
        env:
          GH_TOKEN: ${{ github.token }}
        run: |
          gh api --paginate --slurp "repos/$GITHUB_REPOSITORY/actions/workflows/images.yml/runs?status=success&branch=main&per_page=100" \
            | jq -e '[.[].workflow_runs[] | select(.head_branch == "main" and .conclusion == "success")] | max_by(.created_at)' \
            > target/coverage-images-producer.json
          jq -er '"run_id=\(.id)"' target/coverage-images-producer.json >> "$GITHUB_OUTPUT"
      - name: Download published image run fixtures without rebuilding or publishing
        uses: @@DOWNLOAD@@
        with:
          github-token: ${{ github.token }}
          run-id: ${{ steps.images.outputs.run_id }}
          pattern: image-*-amd64
          path: target/coverage-agent-images
      - name: Require every current image recipe and the authenticated producer
        run: cargo xtask ci coverage-images --dir target/coverage-agent-images --producer target/coverage-images-producer.json >> "$GITHUB_ENV"
      - name: Prepare hosted boundary resources
        run: |
          sudo apt-get update
          sudo apt-get install -y --no-install-recommends openssh-server
          cargo xtask fixtures fetch --tier artifact
      - name: Install tools
        run: |
          rustup component add llvm-tools-preview
          cargo xtask test install-runner
          cargo xtask ci install-tool cargo-llvm-cov
          echo "$PWD/target/xtask-tools" >> "$GITHUB_PATH"
      - name: Verify hosted KVM access for the selected artifact contracts
        run: |
          test -c /dev/kvm
          echo 'KERNEL=="kvm", GROUP="kvm", MODE="0666", OPTIONS+="static_node=kvm"' | sudo tee /etc/udev/rules.d/99-kvm.rules
          sudo udevadm control --reload-rules
          sudo udevadm trigger --name-match=kvm
          sudo udevadm settle
          test -r /dev/kvm && test -w /dev/kvm
      - name: Prepare the owned authenticated registry
        run: bash ci/private-registry.sh prepare
      - name: Measure
        env:
          AWMAN_TEST_HOST_RESOURCES: docker=unix:///var/run/docker.sock,local-registry=127.0.0.1:5000,git-transports,public-network,offline,hypervisor
        run: |
          : "${AWMAN_PRIVATE_REGISTRY_RESOURCES:?private registry setup did not record resources}"
          : "${AWMAN_COVERAGE_AGENT_IMAGES:?image fixtures were not verified}"
          export AWMAN_TEST_HOST_RESOURCES="$AWMAN_TEST_HOST_RESOURCES,$AWMAN_PRIVATE_REGISTRY_RESOURCES,agent-images=$AWMAN_COVERAGE_AGENT_IMAGES"
          bash ci/diagnostic-run.sh target/coverage-telemetry.log cargo xtask test coverage
      - name: Remove the owned private registry and disposable credentials
        if: ${{ always() }}
        run: bash ci/private-registry.sh cleanup
      - name: Report per layer
        run: |
          layers="data engine command frontend"
          for layer in $layers; do
            others=""
            for other in $layers; do
              if [ "$other" != "$layer" ]; then others="$others|src/$other/"; fi
            done
            echo "### Layer: $layer" >> "$GITHUB_STEP_SUMMARY"
            cargo llvm-cov report --summary-only --ignore-filename-regex "(${others#|}|tests/|xtask/|crates/)" | tail -n 3 >> "$GITHUB_STEP_SUMMARY"
          done
          cargo llvm-cov report --lcov --output-path lcov.info
      - name: Upload coverage
        if: ${{ always() }}
        uses: @@UPLOAD@@
        with:
          name: coverage-${{ github.sha }}
          path: |
            lcov.info
            target/coverage-run.json
            target/coverage-telemetry.log
            target/coverage-junit.xml
            target/coverage-records
            target/coverage-images-producer.json
            target/coverage-agent-images/receipt.json
            target/coverage-agent-images/**/*.platform.json
          if-no-files-found: error
          retention-days: 30

  repro-build:
    name: Clean-room reproducibility build (non-blocking)
    runs-on: @@RUNS_ON@@
    timeout-minutes: 45
    steps:
@@CHECKOUT@@
@@RUST@@
      - name: Two clean-room unsigned builds with separate target directories
        run: |
          SOURCE_DATE_EPOCH="$(git log -1 --format=%ct 2>/dev/null || echo 0)"
          export SOURCE_DATE_EPOCH
          for n in 1 2; do
            CARGO_TARGET_DIR="$RUNNER_TEMP/repro-$n" \
              RUSTFLAGS="--remap-path-prefix=$PWD=/build --remap-path-prefix=$RUNNER_TEMP/repro-$n=/target" \
              cargo build -p awman-cli --bin awman --release --locked
          done
          mkdir -p repro
          sha256sum "$RUNNER_TEMP/repro-1/release/awman" "$RUNNER_TEMP/repro-2/release/awman" | tee repro/digests.txt
          a="$(sha256sum "$RUNNER_TEMP/repro-1/release/awman" | cut -d' ' -f1)"
          b="$(sha256sum "$RUNNER_TEMP/repro-2/release/awman" | cut -d' ' -f1)"
          if [ "$a" != "$b" ]; then
            echo "::warning title=Not reproducible::two clean-room builds of this commit differ"
            exit 1
          fi
      - name: Upload digests
        if: ${{ always() }}
        uses: @@UPLOAD@@
        with:
          name: repro-${{ github.sha }}
          path: repro
          if-no-files-found: warn
          retention-days: 30

  audit:
    name: Dependency audit (advisories)
    runs-on: @@RUNS_ON@@
    timeout-minutes: 20
    steps:
@@CHECKOUT@@
@@RUST@@
      - name: Install cargo-deny
        run: |
          cargo xtask ci install-tool cargo-deny
          echo "$PWD/target/xtask-tools/bin" >> "$GITHUB_PATH"
      - name: Check advisories against the current database
        run: cargo deny check advisories

  ci-trends:
    name: Timing trends (p50/p95, queue time, flake rate, cache hit rate)
    needs: full
    if: ${{ !cancelled() }}
    runs-on: @@RUNS_ON@@
    timeout-minutes: 20
    permissions:
      contents: read
      actions: read
    env:
      GH_TOKEN: ${{ github.token }}
    steps:
@@CHECKOUT@@
@@RUST@@
      - name: Collect the last 30 days of timing artifacts
        run: |
          mkdir -p trends/raw
          since="$(date -u -d '30 days ago' +%FT%TZ)"
          gh api --paginate "repos/$GITHUB_REPOSITORY/actions/artifacts?per_page=100" \
            --jq ".artifacts[] | select((.name | startswith(\"timing-\")) and .expired == false and .created_at >= \"$since\") | .id" |
          while IFS= read -r id; do
            gh api "repos/$GITHUB_REPOSITORY/actions/artifacts/$id/zip" > "trends/raw/$id.zip"
            unzip -q -o "trends/raw/$id.zip" -d "trends/raw/$id" || true
          done
          find trends/raw -name history.jsonl -exec cat {} + > trends/history.jsonl || true
          test -s trends/history.jsonl || echo "no timing history yet" >&2
      - name: Report and publish ci-trends
        run: |
          if [ -s trends/history.jsonl ]; then
            cargo xtask evidence history report --store trends/history.jsonl | tee trends/report.txt >> "$GITHUB_STEP_SUMMARY"
            cargo xtask ci timings --store trends/history.jsonl --out trends/timings.json
          else
            echo '{"suite_durations_ms":{},"main_durations_ms":[]}' > trends/timings.json
          fi
      - name: Upload ci-trends
        uses: @@UPLOAD@@
        with:
          name: ci-trends
          path: trends
          if-no-files-found: error
          retention-days: 90

  nightly:
    name: Nightly verdict
    needs: [full, flake-hunt, seeded-defects, mutation, coverage, repro-build, audit, ci-trends]
    if: ${{ always() }}
    runs-on: @@RUNS_ON@@
    timeout-minutes: 10
    steps:
      - name: Verdict (fails closed on required jobs)
        env:
          NEEDS: ${{ toJSON(needs) }}
        run: |
          blocking="full flake-hunt seeded-defects audit"
          diagnostic="mutation coverage repro-build ci-trends"
          status=0
          for job in $blocking; do
            result="$(printf '%s' "$NEEDS" | jq -r --arg j "$job" '.[$j].result')"
            if [ "$result" != success ]; then
              echo "FAIL: $job: $result" | tee -a "$GITHUB_STEP_SUMMARY" >&2
              status=1
            fi
          done
          for job in $diagnostic; do
            result="$(printf '%s' "$NEEDS" | jq -r --arg j "$job" '.[$j].result')"
            if [ "$result" != success ]; then
              echo "warning: $job: $result (diagnostic, does not fail the verdict)" | tee -a "$GITHUB_STEP_SUMMARY"
            fi
          done
          exit "$status"
"####;

pub fn render(m: &Manifest) -> Result<String> {
    let linux = &m.platforms["linux-x64"];
    let mut out = header("Nightly");
    out.push('\n');
    out.push_str(TOP);
    out.push_str(&tpl(
        HEAD,
        &[
            ("RUNS_ON", &runs_on(&linux.runs_on)),
            ("FLAKE_ARCHIVE", &super::ci::flake_archive(m)),
            (
                "CHECKOUT",
                &indent(&checkout_ref(false, "${{ github.sha }}"), 6),
            ),
            ("RUST", &indent(&rust(&linux.toolchain, &[]), 6)),
            ("UPLOAD", UPLOAD),
            ("DOWNLOAD", DOWNLOAD),
            (
                "MUTATION_PARTITIONS",
                &serde_json::to_string(&(0..crate::ci::mutation::PARTITIONS).collect::<Vec<_>>())?,
            ),
        ],
    ));
    let artifact_jobs = artifacts(m)?;
    out = out.replace(
        "needs: [full, flake-hunt",
        &format!("needs: [{}, full, flake-hunt", artifact_jobs.0.join(", ")),
    );
    out = out.replace(
        "blocking=\"full flake-hunt seeded-defects audit\"",
        &format!(
            "blocking=\"{} full flake-hunt seeded-defects audit\"",
            artifact_jobs.0.join(" ")
        ),
    );
    out.push_str(&artifact_jobs.1);
    out = out.replace("needs: [artifact-", "needs: [kit-relocation, artifact-");
    out = out.replace(
        "blocking=\"artifact-",
        "blocking=\"kit-relocation artifact-",
    );
    out.push_str(&format!("\n  kit-relocation:\n    name: Standalone kit relocation\n    runs-on: {}\n    timeout-minutes: 10\n    steps:\n{}\n{}\n      - name: Install pinned runner\n        run: cargo xtask test install-runner\n      - name: Run registered relocation contract\n        run: cargo xtask test run --suite kit-relocation --build linux-x64-default --evidence-dir evidence\n      - name: Retain execution evidence\n        if: ${{{{ always() }}}}\n        uses: {UPLOAD}\n        with:\n          name: kit-relocation\n          path: evidence\n          if-no-files-found: error\n          retention-days: 30\n", runs_on(&linux.runs_on), indent(&checkout_ref(false, "${{ github.sha }}"),6), indent(&rust(&linux.toolchain,&[]),6)));

    Ok(out)
}

/// Scheduled checks use shipping features, exact signed bytes and all declared
/// artifact suites. Native boot is deliberately a separate operator obligation.
fn artifacts(m: &Manifest) -> Result<(Vec<String>, String)> {
    let mut jobs = Vec::new();
    let mut text = String::new();
    let plan = crate::gates::release_plan::create(m)?;
    let suites = &m.gates["nightly-artifacts"].cells[0].suites.join(",");
    let budget = m.gates["nightly-artifacts"]
        .budget_minutes
        .context("nightly-artifacts must declare a cold-job budget")?;
    for a in plan["assets"].as_array().expect("asset array") {
        let build = a["build"].as_str().expect("build");
        let b = &m.builds[build];
        let p = &m.platforms[&b.platform];
        let job = format!("artifact-{build}");
        jobs.push(job.clone());
        let coverage_outputs = if build == "linux-x64-release" {
            "    outputs:\n      coverage_artifact: ${{ steps.coverage-input.outputs.artifact_name }}\n      coverage_binary_sha256: ${{ steps.coverage-input.outputs.binary_sha256 }}\n      coverage_provenance_sha256: ${{ steps.coverage-input.outputs.provenance_sha256 }}\n"
        } else {
            ""
        };
        text.push_str(&format!("\n  {job}:\n    name: Scheduled artifact {build}\n    runs-on: {}\n    timeout-minutes: {budget}\n{coverage_outputs}    steps:\n{}\n{}\n", runs_on(&p.runs_on), indent(&checkout_ref(false, "${{ github.sha }}"), 6), indent(&rust(&p.toolchain, &[]), 6)));
        let mac = p.triple == "aarch64-apple-darwin";
        if mac {
            text.push_str(r####"      - name: Bind cold-build diagnostics to this source and attempt
        run: |
          diagnostics=target/scheduled-artifact-diagnostics
          test ! -e "$diagnostics"
          mkdir -p "$diagnostics"
          test "$(git -C "$GITHUB_WORKSPACE" rev-parse HEAD)" = "$GITHUB_SHA"
          git -C "$GITHUB_WORKSPACE" diff --quiet HEAD --
          printf 'source=%s\ntree=%s\nrun_id=%s\nattempt=%s\n' "$GITHUB_SHA" "$(git -C "$GITHUB_WORKSPACE" rev-parse 'HEAD^{tree}')" "$GITHUB_RUN_ID" "$GITHUB_RUN_ATTEMPT" > "$diagnostics/source.txt"
"####);
        }
        if b.features == "builtin" {
            text.push_str(&format!("      - name: Verified payload\n        run: bash tools/msb-payloads/fetch.sh {}\n", p.triple));
        }
        if p.triple == "aarch64-apple-darwin" {
            text.push_str("      - name: Prepare digest-verified predecessor fixtures before going offline\n        run: cargo xtask fixtures fetch --tier artifact\n");
        }
        let cargo = a["cargo"]
            .as_array()
            .expect("cargo")
            .iter()
            .map(|s| s.as_str().expect("arg"))
            .collect::<Vec<_>>()
            .join(" ");
        let compiler = if mac {
            "bash ci/diagnostic-run.sh target/scheduled-artifact-diagnostics/shipping-build.log "
        } else {
            ""
        };
        text.push_str(&format!(
            "      - name: Build shipping executable\n        run: {compiler}cargo {cargo}\n"
        ));
        let binary = a["binary"].as_str().expect("binary");
        if build == "linux-x64-release" {
            text.push_str(&tpl(r####"      - name: Stage exact shipping input for coverage
        id: coverage-input
        run: |
          test "$(git rev-parse HEAD)" = "$GITHUB_SHA"
          git diff --quiet HEAD --
          stage=target/coverage-shipping
          test ! -e "$stage"
          mkdir -p "$stage"
          cp @@BINARY@@ "$stage/awman"
          printf '{"schema":1,"source":"%s","tree":"%s","run_id":"%s","attempt":%s,"job":"artifact-linux-x64-release","build":"linux-x64-release"}\n' "$GITHUB_SHA" "$(git rev-parse 'HEAD^{tree}')" "$GITHUB_RUN_ID" "$GITHUB_RUN_ATTEMPT" > "$stage/source.json"
          cargo xtask ci digest record --out "$stage/digests.json" "binary=$stage/awman" "provenance=$stage/source.json" >> "$GITHUB_OUTPUT"
          echo "artifact_name=coverage-shipping-$GITHUB_RUN_ID-$GITHUB_RUN_ATTEMPT-$GITHUB_SHA" >> "$GITHUB_OUTPUT"
"####, &[("BINARY", binary)]));
            text.push_str(&format!("      - name: Retain exact shipping input\n        uses: {UPLOAD}\n        with:\n          name: ${{{{ steps.coverage-input.outputs.artifact_name }}}}\n          path: target/coverage-shipping\n          if-no-files-found: error\n          retention-days: 30\n"));
        }
        if a["sign"] == true {
            text.push_str(&format!("      - name: Sign once before validation\n        run: bash tools/macos-sign.sh {binary}\n"));
        }
        if p.triple.contains("windows") {
            text.push_str(&format!("      - name: Exact executable contracts with verified firewall\n        shell: pwsh\n        run: |\n          cargo xtask test install-runner\n          if ($LASTEXITCODE -ne 0) {{ exit $LASTEXITCODE }}\n          $digest = (Get-FileHash -Algorithm SHA256 {binary}).Hash.ToLowerInvariant()\n          ./ci/artifact-offline.ps1 -Artifact {binary} -Sha256 $digest -Build {build} -Suites '{suites}' -Evidence evidence\n"));
        } else {
            let monitor = if mac {
                "bash ci/diagnostic-run.sh target/scheduled-artifact-diagnostics/artifact-contracts.log "
            } else {
                ""
            };
            text.push_str(&format!("      - name: Exact executable contracts\n        run: |\n          cargo xtask test install-runner\n          digest=\"$(shasum -a 256 {binary} | cut -d' ' -f1)\"\n          AWMAN_TEST_HOST_RESOURCES=offline {monitor}cargo xtask test run --suite {suites} --build {build} --artifact \"$PWD/{binary}\" --artifact-sha256 \"$digest\" --evidence-dir evidence\n"));
        }
        text.push_str(&format!("      - name: Retain complete inventory, command exits and JUnit\n        if: ${{{{ always() }}}}\n        uses: {UPLOAD}\n        with:\n          name: nightly-{job}\n          path: evidence\n          if-no-files-found: error\n          retention-days: 30\n"));
        if mac {
            text.push_str(&format!("      - name: Retain cold compiler and validation observations\n        if: ${{{{ always() }}}}\n        uses: {UPLOAD}\n        with:\n          name: nightly-{job}-diagnostics\n          path: target/scheduled-artifact-diagnostics\n          if-no-files-found: error\n          retention-days: 30\n"));
        }
    }
    Ok((jobs, text))
}
