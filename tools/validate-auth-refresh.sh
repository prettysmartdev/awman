#!/usr/bin/env bash
# Collect operator evidence for #77 using the registered manifest runner.
# This does not qualify a provider, change capability flags, or run host agents.
set -uo pipefail
umask 077

usage() {
    cat <<'EOF'
Usage: bash tools/validate-auth-refresh.sh [--focused] [--native] [--dry-run]

Run on the Mac host, or locally in the same checkout on the Linux VM.
Default: manifest/architecture checks, make check, and the complete local gate
with compiled inventories and JUnit. --focused selects the existing auth-related
suites instead of make check and the full local gate (not closure evidence).
--native additionally runs the existing broad native diagnostic. It needs a clean
checkout and Apple Silicon + Apple Containers, or Linux x86_64 + Docker + KVM.
It may take two hours and fetch verified payloads/fixtures. It does not qualify
real-provider OAuth rotation, consumption, or continuation.

No login, credential export, host agent, SSH, release, or deployment is invoked.
Rust 1.94.0 and normal repository build prerequisites must already be installed.
The pinned nextest runner is installed through cargo xtask when needed.
Reports: target/auth-refresh-validation/run-*/ (and a .tar.gz beside it).
Exit 0 = selected checks passed; 1 = failed; 2 = missing prerequisites.
Issue #77 is NOT complete just because this collector exits 0.
EOF
}

focused=false
native=false
dry_run=false
for arg in "$@"; do
    case "$arg" in
        --focused) focused=true ;;
        --native) native=true ;;
        --dry-run) dry_run=true ;;
        --help|-h) usage; exit 0 ;;
        *) printf 'Unknown argument: %s\n' "$arg" >&2; usage >&2; exit 2 ;;
    esac
done

root=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd -P) || exit 2
cd "$root" || exit 2
host="$(uname -s)-$(uname -m)"
# This checkout can be shared between the Linux agent and its Mac host. Never
# execute a copied target/debug/xtask or reuse the other OS's build directory.
export CARGO_TARGET_DIR="$root/target/auth-refresh-build/$host"
export CARGO_INCREMENTAL=0
# Ordinary tests must never inherit an operator's real-resource grants.
unset AWMAN_TEST_HOST_RESOURCES AWMAN_TEST_ARTIFACT AWMAN_TEST_ARTIFACT_SHA256
unset AWMAN_TEST_RUN_CONFIG AWMAN_TEST_EVIDENCE_DIR AWMAN_TEST_TIER
unset INSTA_UPDATE

suites=unit-awman,component-core-internals,component-engine,component-command,component-frontend,component-daemon,component-worker,component-worker-terminal-exchange,component-squad,component-security,component-parity-builtin,component-parity-daemon,component-parity-differential,web
if "$dry_run"; then
    printf 'Host: %s\nBuild cache: %s\n' "$host" "$CARGO_TARGET_DIR"
    printf '%s\n' 'cargo xtask test install-runner' 'cargo xtask gates check' \
        'cargo xtask matrix check' 'make architecture-lint'
    if "$focused"; then
        printf 'cargo xtask test run --suite %s --evidence-dir REPORT/tests\n' "$suites"
    else
        printf '%s\n' 'make check' 'cargo xtask test run --gate local --evidence-dir REPORT/tests'
    fi
    if "$native"; then printf '%s\n' 'make validate-native (clean checkout required)'; fi
    printf '%s\n' 'Native provider qualification remains a separate obligation; see the review note.'
    exit 0
fi

parent="$root/target/auth-refresh-validation"
mkdir -p "$parent" || exit 2
report=$(mktemp -d "$parent/run-$(date -u +%Y%m%dT%H%M%SZ)-XXXXXX") || exit 2
printf 'Report: %s\n' "$report"
printf 'check\tstatus\texit\n' > "$report/checks.tsv"
result=0
record() {
    printf '%s\t%s\t%s\n' "$1" "$2" "$3" >> "$report/checks.tsv"
    printf '[%s] %s (exit %s)\n' "$2" "$1" "$3"
    case "$2" in
        FAILED) result=1 ;;
        BLOCKED) if [ "$result" -eq 0 ]; then result=2; fi ;;
    esac
}
run() {
    local name=$1 code
    shift
    printf '\nRunning %s; log: %s/%s.log\n' "$name" "$report" "$name"
    printf '%q ' "$@" > "$report/$name.command"
    printf '\n' >> "$report/$name.command"
    "$@" 2>&1 | tee "$report/$name.log"
    local statuses=("${PIPESTATUS[@]}")
    code=${statuses[0]}
    if [ "${statuses[1]}" -ne 0 ]; then code=1; fi
    case "$code" in
        0) record "$name" PASSED 0 ;;
        2) record "$name" BLOCKED 2 ;;
        *) record "$name" FAILED "$code" ;;
    esac
    return "$code"
}
finish() {
    local archive="$report.tar.gz"
    {
        printf 'Auth refresh evidence collection: %s\n' "$host"
        printf 'Selected checks exit: %s (0 passed, 1 failed, 2 blocked)\n\n' "$result"
        cat "$report/checks.tsv"
        cat <<'EOF'

ISSUE #77 CLOSURE: NOT ESTABLISHED BY THIS REPORT.
These results cover awman's registered contracts and, if selected, the existing
native runtime diagnostic. They do not establish real-provider credential
consumption, safe rejection-triggered host pings, same-process continuation,
automatic recovery after login, or ACP auth evidence.
The implementation currently leaves those provider mechanisms unqualified.
See aspec/review-notes/0077-auth-refresh-validation.md for the evidence gaps,
implementation prerequisites, and the native qualification protocol.

Return this archive, including run.json, expected inventories, JUnit and logs.
If native validation ran, its packet is also needed; native-packets.txt lists
new evidence directories. Native packet verification requires the same revision.
Logs can contain local paths and test diagnostics; no credentials are requested.
EOF
    } > "$report/summary.txt"
    cat "$report/summary.txt"
    if tar -czf "$archive" -C "$parent" "$(basename "$report")"; then
        printf '\nReturn: %s\n' "$archive"
    else
        printf '\nCould not archive; retain report directory: %s\n' "$report" >&2
        result=1
    fi
}
trap 'result=1; finish; exit 130' INT TERM

missing=false
for tool in git cargo rustc make tar tee; do
    if ! command -v "$tool" >/dev/null 2>&1; then
        record "prerequisite-$tool" BLOCKED 2
        missing=true
    fi
done
if "$missing"; then finish; exit "$result"; fi
if ! git rev-parse --verify HEAD > "$report/commit.txt" 2> "$report/git-error.log"; then
    record git-worktree BLOCKED 2
    printf 'Run this on the host where this checkout has working Git metadata.\n'
    finish; exit "$result"
fi
git status --porcelain=v1 > "$report/source-status.txt" || { record git-status FAILED 1; finish; exit "$result"; }
if command -v shasum >/dev/null 2>&1; then
    digest=(shasum -a 256)
elif command -v sha256sum >/dev/null 2>&1; then
    digest=(sha256sum)
else
    record source-hashing BLOCKED 2; finish; exit "$result"
fi
snapshot() {
    # Include uncommitted/untracked implementation files, not just HEAD. Do not
    # copy source, operator config, .env files, credentials or a Git diff.
    git ls-files -z --cached --others --exclude-standard -- \
        src crates tests xtask ci aspec docs tools web/src web/test web/acceptance \
        .cargo .config third_party Cargo.toml Cargo.lock rust-toolchain.toml Makefile \
        web/package.json web/package-lock.json > "$report/source-files.tmp" || return 1
    while IFS= read -r -d '' path; do
        if [ -f "$path" ]; then "${digest[@]}" "$path" || return 1
        else printf 'MISSING %s\n' "$path"; fi
    done < "$report/source-files.tmp"
}
if ! snapshot > "$report/source-before.sha256"; then
    record source-snapshot FAILED 1; finish; exit "$result"
fi
run toolchain rustc -vV
run cargo-version cargo --version
runner_ready=false
if run install-runner cargo xtask test install-runner; then runner_ready=true; fi
run manifest cargo xtask gates check
run acceptance-matrix cargo xtask matrix check
run architecture make architecture-lint
if "$runner_ready"; then
    if "$focused"; then
        run focused cargo xtask test run --suite "$suites" --evidence-dir "$report/tests"
    else
        run check make check
        # Exactly make test's selection, adding the runner's evidence capture.
        run local-gate cargo xtask test run --gate local --evidence-dir "$report/tests"
    fi
else
    record tests BLOCKED 2
fi
if "$native"; then
    if [ -s "$report/source-status.txt" ]; then
        record native-clean-checkout BLOCKED 2
        printf 'Native diagnostic needs a clean checkout; commit reviewed changes and rerun.\n'
    else
        # Native validation owns capability probes/grants, fixtures, signing,
        # inventory, isolation, cleanup and packet verification. No fallback.
        for dir in "$root"/target/native-validation/*/evidence; do
            [ ! -d "$dir" ] || printf '%s\n' "$dir"
        done > "$report/native-before.txt"
        run native make validate-native
        for dir in "$root"/target/native-validation/*/evidence; do
            if [ -d "$dir" ] && ! grep -Fxq "$dir" "$report/native-before.txt"; then
                printf '%s\n' "$dir"
            fi
        done > "$report/native-packets.txt"
        packet_count=0
        while IFS= read -r dir; do
            packet_count=$((packet_count + 1))
            run "native-verify-$packet_count" cargo xtask native-validation verify "$dir"
        done < "$report/native-packets.txt"
        if [ "$packet_count" -eq 0 ]; then record native-packet-missing BLOCKED 2; fi
    fi
fi
if ! snapshot > "$report/source-after.sha256"; then
    record source-snapshot-after FAILED 1
elif cmp -s "$report/source-before.sha256" "$report/source-after.sha256"; then
    record unchanged-source PASSED 0
else
    record source-changed-during-run FAILED 1
fi
finish
exit "$result"
