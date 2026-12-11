#!/bin/sh
# Fixed SSH payload for the release SBX smoke. The Linux host receives this
# script and the exact asset only: no checkout, toolchain, GitHub token or
# provider key. Every free-text field in a receipt is base64 so the receipt is
# always valid JSON; the controller decodes and verifies it.
#
#   probe
#   stage    <name> <root>
#   run      <name> <nonce> <root> <asset-sha256> <agent> <ready-sandbox> <arch> <min-version> <ready-secs> <step-secs> <create-secs>
#   list     <name> <root>
#   remove   <name> <root> [<sandbox>...]
#   kit-build <name> <root> <predecessor-sha256> <agent> <ready-sandbox> <ready-secs>
#   builder-stop sbx-kit-builder
set -eu
mode=${1:-}
# The SSH account may inherit Git routing through its login environment. The
# smoke repository is private scratch state, so never let Git route elsewhere.
for var in $(env | sed -n 's/^\(GIT_[A-Za-z0-9_]*\)=.*/\1/p'); do unset "$var"; done
export GIT_CONFIG_GLOBAL=/dev/null GIT_CONFIG_NOSYSTEM=1 GIT_CONFIG_SYSTEM=/dev/null GIT_TEMPLATE_DIR=/dev/null GIT_TERMINAL_PROMPT=0

safe() { case "$1" in '' | -* | *[!a-z0-9-]*) printf 'invalid argument\n' >&2; exit 2 ;; esac; }
num() { case "$1" in '' | *[!0-9]*) printf 'invalid number\n' >&2; exit 2 ;; esac; }
semver() { case "$1" in '' | *[!0-9.]*) printf 'invalid version\n' >&2; exit 2 ;; esac; }
# The owned root is always <absolute base>/awman-sbx-release-<name>.
owned_path() {
    case "$1" in /*) ;; *) printf 'root must be absolute\n' >&2; exit 2 ;; esac
    case "$1" in *[!A-Za-z0-9/._-]* | *..*) printf 'invalid root\n' >&2; exit 2 ;; esac
    case "$1" in */awman-sbx-release-"$2") ;; *) printf 'root is not owned by this check\n' >&2; exit 2 ;; esac
}
b64() { if test -f "$1"; then printf '"'; base64 < "$1" | tr -d '\n'; printf '"'; else printf null; fi; }
b64s() { printf '"'; printf '%s' "$1" | base64 | tr -d '\n'; printf '"'; }
digest() { d=$(sha256sum "$1"); printf '%s' "${d%% *}"; }
cli_path() {
    p=$(command -v sbx 2>/dev/null) || return 1
    case "$p" in /*) ;; *) return 1 ;; esac
    readlink -f "$p" 2>/dev/null || printf '%s\n' "$p"
}
parse_version() { sed -n 's/^[^0-9]*\([0-9][0-9]*\.[0-9][0-9]*\.[0-9][0-9]*\).*/\1/p' "$1" | head -n 1; }
# ver_ge <have> <want>: numeric X.Y.Z comparison.
ver_ge() {
    h1=${1%%.*}; hr=${1#*.}; h2=${hr%%.*}; h3=${hr#*.}
    w1=${2%%.*}; wr=${2#*.}; w2=${wr%%.*}; w3=${wr#*.}
    test "$h1" -gt "$w1" && return 0; test "$h1" -lt "$w1" && return 1
    test "$h2" -gt "$w2" && return 0; test "$h2" -lt "$w2" && return 1
    test "$h3" -ge "$w3"
}
# stat_field <pid> <n>: field n of /proc/<pid>/stat, counted after the
# parenthesised command name (which may contain spaces or parentheses).
stat_field() {
    stat_line=$(cat "/proc/$1/stat" 2>/dev/null) || return 1
    printf '%s\n' "${stat_line##*) }" | awk -v n="$(($2 - 2))" '{print $n}'
}
root_state() {
    if test ! -e "$1" && test ! -L "$1"; then printf absent
    elif test -d "$1" && test ! -L "$1" && test -f "$1/owner" && test "$(cat "$1/owner")" = "$2"; then printf owned
    else printf foreign; fi
}
# timeout may lead its own process group. Freeze the authenticated tree before
# cancellation so those children cannot outlive their worker or create more work.
stop_descendant() (
    descendant=$1
    test -r "/proc/$descendant/stat" || exit 0
    kill -STOP "$descendant" 2>/dev/null || exit 0
    for nested in $(cat "/proc/$descendant/task/$descendant/children" 2>/dev/null); do
        stop_descendant "$nested" || exit 1
    done
    kill -KILL "$descendant" 2>/dev/null || true
    descendant_alive() {
        kill -0 "$descendant" 2>/dev/null || return 1
        test "$(stat_field "$descendant" 3)" != Z
    }
    i=0
    while descendant_alive && test "$i" -lt 5; do sleep 1; i=$((i + 1)); done
    ! descendant_alive
)
stop_group_members() {
    owned_group=$1
    for member in /proc/[0-9]*/stat; do
        member_pid=${member#/proc/}; member_pid=${member_pid%/stat}
        test "$member_pid" != "$owned_group" || continue
        if test "$(stat_field "$member_pid" 5)" = "$owned_group"; then
            stop_descendant "$member_pid" || return 1
        fi
    done
}
stop_children() { stop_group_members "$$"; }
stop_worker() {
    worker_root=$1; worker_name=$2
    test -f "$worker_root/worker" || return 0
    read -r worker_pid worker_start worker_owner < "$worker_root/worker" || return 1
    case "$worker_pid:$worker_start:$worker_owner" in *[!0-9:a-z-]* | ::*) return 1 ;; esac
    test "$worker_owner" = "$worker_name" || return 1
    worker_alive() {
        kill -0 "$worker_pid" 2>/dev/null || return 1
        test "$(stat_field "$worker_pid" 3)" != Z
    }
    # A dead leader can leave members in its process group. The kernel does not
    # reuse a PID while it is still a live process-group ID, so any members are
    # this worker's and are stopped before cleanup proceeds.
    if ! worker_alive; then
        stop_group_members "$worker_pid"
        return
    fi
    current_start=$(stat_field "$worker_pid" 22 || true)
    cmdline=$(tr '\000' ' ' < "/proc/$worker_pid/cmdline" 2>/dev/null || true)
    # Another start time: the worker exited and an unrelated process reused its
    # PID (so no group of ours can remain). It is gone, and that process is not ours.
    test "$current_start" = "$worker_start" || return 0
    case "$cmdline" in *"-s -- run $worker_name "* | *"-s -- admit $worker_name "* | *"-s -- kit-build $worker_name "*) ;; *) return 1 ;; esac
    kill -STOP "$worker_pid" 2>/dev/null || return 1
    for descendant in $(cat "/proc/$worker_pid/task/$worker_pid/children" 2>/dev/null); do
        stop_descendant "$descendant" || return 1
    done
    stop_group_members "$worker_pid" || return 1
    # The explicit signal disambiguates a negative process-group ID. dash's
    # kill builtin rejects `--` here, which would fall back to only the leader.
    kill -KILL "-$worker_pid" 2>/dev/null || kill -KILL "$worker_pid" 2>/dev/null || true
    i=0
    while worker_alive && test "$i" -lt 5; do sleep 1; i=$((i + 1)); done
    if worker_alive; then
        kill -KILL "-$worker_pid" 2>/dev/null || kill -KILL "$worker_pid" 2>/dev/null || true
        i=0
        while worker_alive && test "$i" -lt 5; do sleep 1; i=$((i + 1)); done
    fi
    ! worker_alive
}
need() {
    for tool in "$@"; do
        command -v "$tool" > /dev/null 2>&1 || { printf 'missing tool on the SSH account PATH: %s\n' "$tool" >&2; exit 2; }
    done
}

# Read-only Docker state. A probe error is a fact, never fabricated success.
# Each child has both a deadline and a closed stdin.
fact() {
    label=$1; shift
    if timeout --foreground -k 5s 20 "$@" < /dev/null > "$tmp/$label" 2> "$tmp/$label.stderr"; then
        printf '0' > "$tmp/$label.exit"
    else printf '%s' "$?" > "$tmp/$label.exit"; fi
}
global_state() {
    context=$(timeout --foreground -k 5s 20 docker context show < /dev/null 2>/dev/null) || return 1
    builder=$(timeout --foreground -k 5s 20 docker buildx inspect < /dev/null 2>/dev/null) || return 1
    printf '%s\n%s\n' "$context" "$builder" | sed -n '/^Name:/p;1p'
    for config in "$HOME/.docker/config.json" "$HOME/.docker/buildx/current"; do
        if test -f "$config"; then digest "$config"; else printf absent; fi
        printf '\n'
    done
}
case "$mode" in
probe)
    # Emit a precise missing-tool receipt even if the probe cannot bootstrap.
    missing=; sep=
    for tool in uname sha256sum base64 timeout git sed cat cmp setsid awk tr mktemp readlink docker env head grep date rm mkdir chmod sleep wc ln; do
        if ! command -v "$tool" > /dev/null 2>&1; then missing="$missing$sep\"$tool\""; sep=,; fi
    done
    for tool in uname sha256sum base64 timeout mktemp sed cat tr readlink head; do
        if ! command -v "$tool" > /dev/null 2>&1; then
            printf '{"schema":1,"tools_missing":[%s]}\n' "$missing"; exit 0
        fi
    done
    tmp=$(mktemp -d "${TMPDIR:-/tmp}/awman-sbx-probe.XXXXXXXX")
    trap 'rm -rf "$tmp"' EXIT
    uname -s > "$tmp/os"; uname -m > "$tmp/arch"; uname -r > "$tmp/build"
    host=$(uname -n | sha256sum); host=${host%% *}
    cli=; version=; sha=; session=null
    if cli=$(cli_path); then
        sha=$(digest "$cli")
        if timeout --foreground -k 5s 20 "$cli" --version < /dev/null > "$tmp/version" 2> "$tmp/version.stderr"; then version=$(parse_version "$tmp/version"); fi
        if timeout --foreground -k 5s 20 "$cli" --no-input ls --json < /dev/null > "$tmp/listing" 2> "$tmp/listing.stderr"; then session=0; else session=$?; fi
    else cli=; fi
    fact docker_server docker version --format '{{.Server.Version}}'
    fact buildx_version docker buildx version
    fact builder docker buildx inspect
    fact image_store docker info --format '{{json .DriverStatus}}'
    fact docker_context docker context show
    printf '{"schema":1,"os":%s,"arch":%s,"os_build":%s,"hostname_sha256":"%s",' "$(b64 "$tmp/os")" "$(b64 "$tmp/arch")" "$(b64 "$tmp/build")" "$host"
    printf '"cli":%s,"cli_version":"%s","cli_sha256":"%s","session":%s,"listing":%s,"tools_missing":[%s],' "$(b64s "$cli")" "$version" "$sha" "$session" "$(b64 "$tmp/listing")" "$missing"
    for label in docker_server buildx_version builder image_store docker_context; do
        printf '"%s":{"exit":%s,"stdout":%s},' "$label" "$(cat "$tmp/$label.exit")" "$(b64 "$tmp/$label")"
    done
    printf '"buildx_builder_env":%s,"docker_context_env":%s}\n' "$(b64s "${BUILDX_BUILDER:-}")" "$(b64s "${DOCKER_CONTEXT:-}")"
    exit 0
    ;;
admit)
    test $# -eq 5 || exit 2
    name=$2; root=$3; selected_builder=$4; secs=$5
    safe "$name"; owned_path "$root" "$name"; num "$secs"
    case "$selected_builder" in -) ;; '' | *[!A-Za-z0-9_.-]*) exit 2 ;; esac
    test "$(root_state "$root" "$name")" = owned || exit 4
    cd "$root"
    worker_start=$(stat_field "$$" 22)
    printf '%s %s %s\n' "$$" "$worker_start" "$name" > worker
    export_exit=null; export_bytes=0; export_sha=; before=; after=; blocked=
    admit_finish() {
        result=$?
        trap - EXIT HUP INT TERM
        set +e
        children_clean=true
        stop_children || { children_clean=false; blocked=worker-cleanup-unverified; result=1; }
        after=$(global_state) || { blocked=global-state-unreadable; result=1; }
        # Unreadable state is reported as such, never as a change.
        if test "$blocked" != global-state-unreadable && test "$before" != "$after"; then blocked=global-docker-config-changed; result=1; fi
        printf '{"schema":1,"mode":"admit","name":"%s","root":"%s","exit":%s,"export_exit":%s,"blocked":"%s","builder":%s,"export_bytes":%s,"export_sha256":"%s","global_before":%s,"global_after":%s,"raw_logs":{"stdout":%s,"stderr":%s}}\n' "$name" "$root" "$result" "$export_exit" "$blocked" "$(b64s "$selected_builder")" "$export_bytes" "$export_sha" "$(b64s "$before")" "$(b64s "$after")" "$(b64 "$root/export.stdout")" "$(b64 "$root/export.stderr")" > "$root/receipt.json"
        exec 3< "$root/receipt.json"
        cd /
        if "$children_clean"; then rm -rf "$root" || exit 1; fi
        if "$children_clean"; then test "$(root_state "$root" "$name")" = absent || exit 1; fi
        cat <&3
        exec 3<&-
        exit "$result"
    }
    trap admit_finish EXIT
    trap 'exit 1' HUP INT TERM
    before=$(global_state) || { blocked=global-state-unreadable; exit 1; }
    mkdir ctx
    printf 'FROM scratch\nCOPY marker /marker\n' > ctx/Dockerfile
    printf '%s\n' "$name" > ctx/marker
    set -- docker buildx build
    test "$selected_builder" = - || set -- "$@" --builder "$selected_builder"
    printf 'release-sbx-linux: admission OCI export started (%s s deadline)\n' "$secs" >&2
    if timeout --foreground -k 5s "$secs" "$@" --provenance=false --sbom=false --output "type=oci,dest=$root/export.tar" "$root/ctx" < /dev/null > export.stdout 2> export.stderr; then export_exit=0; else export_exit=$?; blocked=sbx-oci-export-unsupported; exit 2; fi
    test -s export.tar || { blocked=sbx-oci-export-unsupported; exit 2; }
    export_bytes=$(wc -c < export.tar | tr -d ' ')
    export_sha=$(digest export.tar)
    exit 0
    ;;
admission-list)
    test $# -eq 3 || exit 2
    name=$2; root=$3
    safe "$name"; owned_path "$root" "$name"
    printf '{"schema":1,"root":"%s"}\n' "$(root_state "$root" "$name")"
    exit 0
    ;;
stage)
    test $# -eq 3 || exit 2
    name=$2; root=$3
    safe "$name"; owned_path "$root" "$name"
    if test -e "$root" || test -L "$root"; then printf 'owned root already exists\n' >&2; exit 3; fi
    umask 077
    mkdir -m 700 "$root"
    printf '%s' "$name" > "$root/owner"
    exit 0
    ;;
list)
    test $# -eq 3 || exit 2
    name=$2; root=$3
    safe "$name"; owned_path "$root" "$name"
    need base64 timeout mktemp
    tmp=$(mktemp -d "${TMPDIR:-/tmp}/awman-sbx-list.XXXXXXXX")
    trap 'rm -rf "$tmp"' EXIT
    code=127
    if cli=$(cli_path); then
        if timeout --foreground -k 5s 60 "$cli" --no-input ls --json < /dev/null > "$tmp/listing" 2> "$tmp/listing.stderr"; then code=0; else code=$?; fi
    fi
    test "$code" -eq 0 || rm -f "$tmp/listing"
    printf '{"schema":1,"listing_exit":%s,"listing":%s,"root":"%s"}\n' "$code" "$(b64 "$tmp/listing")" "$(root_state "$root" "$name")"
    exit 0
    ;;
remove)
    test $# -ge 3 || exit 2
    name=$2; root=$3
    safe "$name"; owned_path "$root" "$name"
    shift 3
    result=0
    need timeout awk tr sleep
    # Claims are written after the absent-name check, before each mutation.
    state=$(root_state "$root" "$name")
    test "$state" != foreign || { printf 'owned root does not authenticate cleanup\n' >&2; exit 4; }
    # Explicit names come only from the controller's durable claimed intent.
    stop_worker "$root" "$name" || { printf 'owned remote worker could not be reconciled\n' >&2; exit 4; }
    for claim in "$root/sandbox-claim" "$root/ready-claim"; do
        if test -f "$claim"; then claimed=$(cat "$claim"); safe "$claimed"; case " $* " in *" $claimed "*) ;; *) set -- "$@" "$claimed" ;; esac; fi
    done
    if test $# -gt 0; then
        cli=$(cli_path) || { printf 'sbx is not on the SSH account PATH\n' >&2; exit 2; }
        listing=$(timeout --foreground -k 5s 60 "$cli" --no-input ls --json < /dev/null) || exit 4
        for sandbox in "$@"; do
            safe "$sandbox"
            # An attempted create may never have materialized. Absence is
            # already a clean result; do not depend on rm's missing-name policy.
            case "$listing" in
                *\"$sandbox\"*) timeout --foreground -k 5s 60 "$cli" --no-input rm --force "$sandbox" < /dev/null || result=1 ;;
            esac
        done
    fi
    if test $# -gt 0; then
        listing=$(timeout --foreground -k 5s 60 "$cli" --no-input ls --json < /dev/null) || exit 4
        for sandbox in "$@"; do
            case "$listing" in *\"$sandbox\"*) printf 'owned sandbox survived removal\n' >&2; exit 4 ;; esac
        done
    fi
    test "$result" -eq 0 || exit "$result"
    # Only a root whose owner file names this check is removed.
    if test "$(root_state "$root" "$name")" = owned; then rm -rf "$root" || result=1; fi
    exit "$result"
    ;;
kit-build)
    # Environment readiness only (WI 0140): the cached, digest-verified
    # predecessor runs `awman ready --prepare-only` against the account's SBX
    # kit builder. Never candidate evidence. The controller judges the result.
    test $# -eq 7 || exit 2
    name=$2; root=$3; sha=$4; agent=$5; ready_sandbox=$6; secs=$7
    safe "$name"; owned_path "$root" "$name"; safe "$agent"; safe "$ready_sandbox"; num "$secs"
    case "$sha" in *[!0-9a-f]*) exit 2 ;; esac
    test "${#sha}" -eq 64 || exit 2
    need sha256sum base64 timeout git sed cat tr grep mkdir rm chmod cp ln env awk
    if test -e "$root" || test -L "$root"; then printf 'owned root already exists\n' >&2; exit 3; fi
    umask 077
    mkdir -m 700 "$root"
    printf '%s' "$name" > "$root/owner"
    cd "$root"
    worker_start=$(stat_field "$$" 22)
    printf '%s %s %s\n' "$$" "$worker_start" "$name" > worker
    input=not-cached; ready_ran=false; ready_exit=null; blocked=; cli=; cli_sha=; version=; cleanup_verified=true
    kit_finish() {
        result=$?
        trap - EXIT HUP INT TERM
        set +e
        stop_children || { cleanup_verified=false; result=1; }
        # The readiness sandbox did not exist before; a failed listing is never absence.
        if "$ready_ran"; then
            ok=false
            timeout --foreground -k 5s 60 "$cli" --no-input ls --json < /dev/null > "$root/final.json" 2> /dev/null && ok=true
            if "$ok" && listed "$root/final.json" "$ready_sandbox"; then
                timeout --foreground -k 5s 60 "$cli" --no-input rm --force "$ready_sandbox" < /dev/null > /dev/null 2>&1
                ok=false
                timeout --foreground -k 5s 60 "$cli" --no-input ls --json < /dev/null > "$root/final.json" 2> /dev/null && ok=true
            fi
            if ! "$ok" || listed "$root/final.json" "$ready_sandbox"; then cleanup_verified=false; result=1; fi
        fi
        printf '{"schema":1,"mode":"kit-build","name":"%s","input":"%s","blocked":"%s","cli_sha256":"%s","cli_version":"%s","ready_ran":%s,"ready_exit":%s,"cleanup_verified":%s,"stdout":%s,"stderr":%s}\n' \
            "$name" "$input" "$blocked" "$cli_sha" "$version" "$ready_ran" "$ready_exit" "$cleanup_verified" "$(b64 "$root/ready.stdout")" "$(b64 "$root/ready.stderr")" > "$root/receipt.json"
        exec 3< "$root/receipt.json"
        cd /
        if "$cleanup_verified"; then rm -rf "$root" || result=1; else printf 'release-sbx-linux: retaining kit-build root for reconciliation\n' >&2; fi
        cat <&3
        exec 3<&-
        case "$result" in 0 | 1 | 2) ;; *) result=1 ;; esac
        exit "$result"
    }
    listed() { grep -q "\"$2\"" "$1"; }
    trap kit_finish EXIT
    trap 'exit 1' HUP INT TERM
    exe=$HOME/.cache/awman-release/fixtures/$sha
    test -f "$exe" || exit 0
    # Never execute the cache path: copy, chmod 0700, verify the copy.
    test "$(digest "$exe")" = "$sha" || { blocked='input-digest'; exit 2; }
    cp "$exe" "$root/awman"
    chmod 700 "$root/awman"
    test "$(digest "$root/awman")" = "$sha" || { blocked='input-digest'; exit 2; }
    input=executed
    cli=$(cli_path) || { cli=; blocked=sbx-cli-missing; exit 2; }
    cli_sha=$(digest "$cli")
    timeout --foreground -k 5s 20 "$cli" --version < /dev/null > "$root/version.out" 2> /dev/null || { blocked=sbx-cli-missing; exit 2; }
    version=$(parse_version "$root/version.out")
    timeout --foreground -k 5s 60 "$cli" --no-input ls --json < /dev/null > "$root/pre.json" 2> /dev/null || { blocked=sbx-not-signed-in; exit 2; }
    if listed "$root/pre.json" "$ready_sandbox"; then blocked=sbx-name-occupied; exit 2; fi
    mkdir "$root/repo" "$root/awman-home" "$root/bin"
    test "$(cd "$root/repo" && pwd -P)" = "$root/repo" || { blocked=repo-path; exit 2; }
    ln -s "$cli" "$root/bin/sbx"
    printf '%s\n' '{"runtime":{"kind":"sbx"},"agents":{"auth":{"mode":"none","refresh":{"enabled":false}}}}' > "$root/awman-home/config.json"
    (
        cd "$root/repo"
        HOME=$root/repo XDG_CONFIG_HOME=$root/repo
        export HOME XDG_CONFIG_HOME
        timeout --foreground -k 5s 30 git init -q
        timeout --foreground -k 5s 30 git -c user.name=awman-smoke -c user.email=smoke@awman.invalid -c commit.gpgsign=false commit -q --allow-empty -m 'awman kit build'
    ) < /dev/null > "$root/repo.log" 2>&1 || { blocked=repo; exit 2; }
    for var in $(env | sed -n 's/^\(AWMAN_[A-Za-z0-9_]*\)=.*/\1/p'); do unset "$var"; done
    unset ANTHROPIC_API_KEY CLAUDE_CODE_OAUTH_TOKEN OPENAI_API_KEY GEMINI_API_KEY GOOGLE_API_KEY GH_TOKEN GITHUB_TOKEN 2> /dev/null || true
    printf '%s' "$ready_sandbox" > "$root/ready-claim"
    ready_ran=true
    if (cd "$root/repo" && PATH="$root/bin:$PATH" AWMAN_HOME="$root/awman-home" timeout --foreground -k 5s "$secs" "$root/awman" ready --agent "$agent" --prepare-only --json < /dev/null > "$root/ready.stdout" 2> "$root/ready.stderr"); then ready_exit=0; else ready_exit=$?; fi
    exit 0
    ;;
builder-stop)
    # Stops exactly the SBX kit builder (UNVERIFIED name; see release_kit_build.rs).
    test $# -eq 2 || exit 2
    case "$2" in sbx-kit-builder) ;; *) exit 2 ;; esac
    need timeout
    cli=$(cli_path) || { printf 'sbx is not on the SSH account PATH\n' >&2; exit 2; }
    timeout --foreground -k 5s 120 "$cli" --no-input stop "$2" < /dev/null > /dev/null 2>&1
    exit $?
    ;;
run) ;;
*) printf 'unknown mode\n' >&2; exit 2 ;;
esac

test $# -eq 12 || { printf 'wrong argument count\n' >&2; exit 2; }
name=$2; nonce=$3; root=$4; asset_sha=$5; agent=$6; ready_sandbox=$7; want_arch=$8
min=$9; ready_secs=${10}; step_secs=${11}; create_secs=${12}
for value in "$name" "$nonce" "$asset_sha" "$agent" "$ready_sandbox"; do safe "$value"; done
case "$want_arch" in
    x86_64 | aarch64) ;;
    *) printf 'invalid architecture\n' >&2; exit 2 ;;
esac
semver "$min"; num "$ready_secs"; num "$step_secs"; num "$create_secs"
owned_path "$root" "$name"
need uname sha256sum base64 timeout git sed cat cmp setsid awk tr grep date mkdir rm chmod ln
test "$(uname -s)" = Linux || { printf 'LINUX_HOST must run Linux\n' >&2; exit 2; }
arch=$(uname -m)
test "$arch" = "$want_arch" || { printf 'LINUX_HOST architecture %s is not %s\n' "$arch" "$want_arch" >&2; exit 2; }
test "$(root_state "$root" "$name")" = owned || { printf 'owned root was not staged\n' >&2; exit 2; }
test -f "$root/awman" || { printf 'asset was not staged\n' >&2; exit 2; }
cd "$root"
test "$(pwd -P)" = "$root" || { printf 'owned root resolves elsewhere\n' >&2; exit 2; }
logs=$root/logs
mkdir "$logs" "$root/workspace"
worker_start=$(stat_field "$$" 22)
printf '%s %s %s\n' "$$" "$worker_start" "$name" > "$root/worker"
cd "$root/workspace"
workspace=$(pwd -P)
created=false
round_trip=false
ready_ran=false
ready_exit=null
ready_error=
blocked=
version=
cli=
cli_sha=
global_before=
global_after=
cli_after=
uname -r > "$logs/os-build"
host=$(uname -n | sha256sum); host=${host%% *}
: > "$logs/steps"
: > "$logs/timings" || true
# Host-reported UTC (1 s resolution) and boot-scoped monotonic time (10 ms).
# Timing failures never short-circuit runtime work or owned cleanup.
timing_clock="linux:$(cat /proc/sys/kernel/random/boot_id):$"
timing_begin() {
    timing_at=$(date -u +%Y-%m-%dT%H:%M:%SZ 2>/dev/null || true)
    timing_ns=$(awk '{printf "%.0f", $1 * 1000000000}' /proc/uptime 2>/dev/null || true)
}
timing_end() {
    timing_end_at=$(date -u +%Y-%m-%dT%H:%M:%SZ 2>/dev/null || true)
    timing_end_ns=$(awk '{printf "%.0f", $1 * 1000000000}' /proc/uptime 2>/dev/null || true)
    test -n "$timing_ns" && test -n "$timing_end_ns" || return 0
    if test -s "$logs/timings"; then printf ',' >> "$logs/timings" || true; fi
    printf '{"event":"%s","stage":"%s","begin_at":"%s","begin_ns":%s,"end_at":"%s","end_ns":%s,"exit":%s}' "$1" "$2" "$timing_at" "$timing_ns" "$timing_end_at" "$timing_end_ns" "$3" >> "$logs/timings" || true
}

timing_started_at=$(date -u +%Y-%m-%dT%H:%M:%SZ 2>/dev/null || true)
timing_started_ns=$(awk '{printf "%.0f", $1 * 1000000000}' /proc/uptime 2>/dev/null || true)

step() {
    phase=$1
    shift
    limit=$step_secs
    test "$phase" = create && limit=$create_secs
    printf 'release-sbx-linux: %s started\n' "$phase" >&2
    timing_begin
    # The probe is streamed through `sh -s`; children must not read its script.
    if timeout --foreground -k 5s "$limit" "$@" < /dev/null > "$logs/$phase.stdout" 2> "$logs/$phase.stderr"; then code=0; else code=$?; fi
    case "$phase" in remove | cleanup) timing_event=check.cleanup ;; *) timing_event=check.run ;; esac
    timing_end "$timing_event" "$phase" "$code"
    if test -s "$logs/steps"; then printf ',' >> "$logs/steps"; fi
    printf '"%s":%s' "$phase" "$code" >> "$logs/steps"
    if test "$code" -eq 0; then
        printf 'release-sbx-linux: %s passed (%s s)\n' "$phase" "$(( (${timing_end_ns:-0} - ${timing_ns:-0}) / 1000000000 ))" >&2
    else
        printf 'release-sbx-linux: %s failed (exit %s, %s s)\n' "$phase" "$code" "$(( (${timing_end_ns:-0} - ${timing_ns:-0}) / 1000000000 ))" >&2
    fi
    return "$code"
}
# A bounded call that is not a lifecycle step.
call() {
    label=$1; limit=$2
    shift 2
    printf 'release-sbx-linux: %s started\n' "$label" >&2
    timing_begin
    if timeout --foreground -k 5s "$limit" "$@" < /dev/null > "$logs/$label.stdout" 2> "$logs/$label.stderr"; then code=0; else code=$?; fi
    timing_end check.cleanup "$label" "$code"
    printf 'release-sbx-linux: %s exit %s\n' "$label" "$code" >&2
    return "$code"
}
listed() { grep -q "\"$2\"" "$1"; }

finish() {
    result=$?
    trap - EXIT HUP INT TERM
    set +e
    cleanup_verified=true
    # Stop every owned descendant before any removal or absence listing:
    # `timeout --foreground` signals only its direct child, so a surviving
    # grandchild could create a sandbox after the listings below.
    stop_children || { result=1; cleanup_verified=false; }
    global_after=$(global_state) || { ready_error=global-state-unreadable; result=1; }
    if test "$global_before" != "$global_after"; then ready_error=global-docker-config-changed; result=1; fi
    # Names were absent before their durable claims were written.
    if "$created"; then
        step remove "$cli" --no-input rm --force "$name" || { result=1; cleanup_verified=false; }
    fi
    if test -n "$cli"; then
        step cleanup "$cli" --no-input ls --json || { if "$created"; then result=1; cleanup_verified=false; fi; }
        if "$created" && listed "$logs/cleanup.stdout" "$name"; then result=1; cleanup_verified=false; fi
    fi
    # The readiness sandbox did not exist before readiness ran, so it is ours.
    # Absence is proven only by a listing that succeeded: a failed listing
    # leaves an empty file, which must never read as "not listed".
    if "$ready_ran"; then
        final_listed=false
        call ready-final "$step_secs" "$cli" --no-input ls --json && final_listed=true
        if "$final_listed" && listed "$logs/ready-final.stdout" "$ready_sandbox"; then
            call ready-remove "$step_secs" "$cli" --no-input rm --force "$ready_sandbox" || result=1
            final_listed=false
            call ready-final "$step_secs" "$cli" --no-input ls --json && final_listed=true
        fi
        if ! "$final_listed" || listed "$logs/ready-final.stdout" "$ready_sandbox"; then result=1; cleanup_verified=false; fi
    fi
    if test -n "$cli" && test -f "$cli"; then cli_after=$(digest "$cli"); fi
    if test -n "$blocked" && test "$result" -eq 0; then result=2; fi
    # The script's own exit is 0, 1 or 2. A step's code (for example sbx
    # exiting 255) must never look like SSH's lost-connection status.
    case "$result" in 0 | 1 | 2) ;; *) result=1 ;; esac
    # Keep the receipt on an open descriptor while removing its directory.
    # The controller must never receive a completed receipt before the owned
    # root is gone, even when SSH or setsid forks on the remote host.
    {
    printf '{"schema":1,"mode":"release","target":"linux/%s","sandbox":"%s","root":"%s",' "$arch" "$name" "$root"
    printf '"cli":%s,"cli_version":"%s","cli_sha256":"%s","cli_sha256_after":"%s",' "$(b64s "$cli")" "$version" "$cli_sha" "$cli_after"
    printf '"global_before":%s,"global_after":%s,' "$(b64s "$global_before")" "$(b64s "$global_after")"
    printf '"exit":%s,"blocked":"%s","guest_round_trip":%s,"sandbox_claimed":%s,"ready_claimed":%s,"steps":{' "$result" "$blocked" "$round_trip" "$created" "$ready_ran"
    cat "$logs/steps"
    printf '} ,"timing_clock":"%s","timing_started_at":"%s","timing_started_ns":%s,"timings":[' "$timing_clock" "$timing_started_at" "${timing_started_ns:-null}"
    cat "$logs/timings" 2>/dev/null || true
    printf '],"session":%s,"inspection":%s,"cleanup":%s,' "$(b64 "$logs/session.stdout")" "$(b64 "$logs/inspect.stdout")" "$(b64 "$logs/cleanup.stdout")"
    printf '"host_probe":%s,"guest_probe":%s,' "$(b64 "$workspace/.host-probe")" "$(b64 "$workspace/.guest-probe")"
    printf '"os_build":%s,"hostname_sha256":"%s","asset_sha256":"%s","asset_version":%s,' "$(b64 "$logs/os-build")" "$host" "$asset_now" "$(b64 "$logs/asset-version.stdout")"
    printf '"ready_sandbox":"%s","ready":{"ran":%s,"exit":%s,"error":"%s",' "$ready_sandbox" "$ready_ran" "$ready_exit" "$ready_error"
    printf '"stdout":%s,"stderr":%s,"pre":%s,"final":%s},"raw_logs":{' "$(b64 "$logs/ready.stdout")" "$(b64 "$logs/ready.stderr")" "$(b64 "$logs/ready-pre.stdout")" "$(b64 "$logs/ready-final.stdout")"
    separator=
    for file in "$logs"/*; do
        test -f "$file" || continue
        key=${file##*/}
        case "$key" in *[!A-Za-z0-9._-]*) continue ;; esac
        printf '%s"%s":%s' "$separator" "$key" "$(b64 "$file")"
        separator=,
    done
    printf '}}\n'
    } > "$root/receipt.json"
    exec 3< "$root/receipt.json"
    cd /
    if "$cleanup_verified"; then rm -rf "$root"; else printf 'release-sbx-linux: retaining owned root for reconciliation\n' >&2; fi || { printf 'release-sbx-linux: owned root could not be removed\n' >&2; result=1; }
    cat <&3
    exec 3<&-
    exit "$result"
}
asset_now=
trap finish EXIT
trap 'exit 1' HUP INT TERM

global_before=$(global_state) || { ready_error=global-state-unreadable; exit 1; }
cli=$(cli_path) || { cli=; blocked=sbx-cli-missing; exit 2; }
cli_sha=$(digest "$cli")
step version "$cli" --version || { blocked=sbx-cli-missing; exit 2; }
version=$(parse_version "$logs/version.stdout")
test -n "$version" || { blocked=sbx-cli-too-old; exit 2; }
ver_ge "$version" "$min" || { blocked=sbx-cli-too-old; exit 2; }
step session "$cli" --no-input ls --json || { blocked=sbx-not-signed-in; exit 2; }
# GIT_CONFIG_GLOBAL/GIT_CONFIG_SYSTEM are ignored before Git 2.32, which would
# let the account's Git configuration reach the smoke repository.
timeout --foreground -k 5s 20 git --version < /dev/null > "$logs/git-version.stdout" 2>&1 || { blocked=git-too-old; exit 2; }
git_version=$(parse_version "$logs/git-version.stdout")
{ test -n "$git_version" && ver_ge "$git_version" 2.32.0; } || { blocked=git-too-old; exit 2; }
if listed "$logs/session.stdout" "$name"; then blocked=sbx-name-occupied; exit 2; fi
printf '%s\n' "$nonce" > .host-probe
# create refuses an occupied name; do not use --force or attach by name here.
printf '%s' "$name" > "$root/sandbox-claim"
created=true
step create "$cli" --no-input create --name "$name" shell "$workspace"
step inspect "$cli" --no-input inspect "$name" --json
guest='set -eu; cd "$2"; test "$(uname -s)" = Linux; test "$(cat .host-probe)" = "$1"; printf "%s\n" "$1" > .guest-probe'
step exec "$cli" --no-input exec -w "$workspace" "$name" sh -c "$guest" awman-validation "$nonce" "$workspace"
cmp .host-probe .guest-probe
rm .guest-probe
step run "$cli" --no-input run --name "$name" -- -c "$guest" awman-validation "$nonce" "$workspace"
cmp .host-probe .guest-probe
step stop "$cli" --no-input stop "$name"
step restart "$cli" --no-input exec -w "$workspace" "$name" sh -c 'test "$(cat .guest-probe)" = "$1"' awman-validation "$nonce"
round_trip=true

# Exact-asset readiness through the production runtime selection, with
# private awman state and no AWMAN_* or provider variables.
asset_now=$(digest "$root/awman")
test "$asset_now" = "$asset_sha" || { ready_error=asset-digest; exit 1; }
chmod 700 "$root/awman"
mkdir "$root/repo" "$root/awman-home" "$root/bin"
# Pin only the fingerprinted SBX executable without rerouting Docker or Git.
ln -s "$cli" "$root/bin/sbx"
PATH="$root/bin:$PATH"
export PATH
printf '%s\n' '{"runtime":{"kind":"sbx"},"agents":{"auth":{"mode":"none","refresh":{"enabled":false}}}}' > "$root/awman-home/config.json"
(
    cd "$root/repo"
    # A private HOME as well, so no account Git configuration can apply.
    HOME=$root/repo XDG_CONFIG_HOME=$root/repo
    export HOME XDG_CONFIG_HOME
    for var in $(env | sed -n 's/^\(GIT_[A-Za-z0-9_]*\)=.*/\1/p'); do unset "$var"; done
    export GIT_CONFIG_GLOBAL=/dev/null GIT_CONFIG_NOSYSTEM=1 GIT_CONFIG_SYSTEM=/dev/null GIT_TEMPLATE_DIR=/dev/null
    export GIT_TERMINAL_PROMPT=0
    timeout --foreground -k 5s 30 git init -q
    timeout --foreground -k 5s 30 git -c user.name=awman-smoke -c user.email=smoke@awman.invalid -c commit.gpgsign=false commit -q --allow-empty -m 'awman release smoke'
) < /dev/null > "$logs/repo.log" 2>&1 || { ready_error=repo; exit 1; }
test "$(cd "$root/repo" && pwd -P)" = "$root/repo" || { ready_error=repo-path; exit 1; }
repo_top=$(cd "$root/repo" && timeout --foreground -k 5s 30 git rev-parse --show-toplevel < /dev/null)
test "$repo_top" = "$root/repo" || { ready_error=repo-git-root; exit 1; }
call ready-pre "$step_secs" "$cli" --no-input ls --json || { ready_error=listing; exit 1; }
if listed "$logs/ready-pre.stdout" "$ready_sandbox"; then blocked=sbx-name-occupied; exit 2; fi
for var in $(env | sed -n 's/^\(AWMAN_[A-Za-z0-9_]*\)=.*/\1/p'); do unset "$var"; done
unset ANTHROPIC_API_KEY CLAUDE_CODE_OAUTH_TOKEN OPENAI_API_KEY GEMINI_API_KEY GOOGLE_API_KEY GH_TOKEN GITHUB_TOKEN 2> /dev/null || true
export AWMAN_HOME="$root/awman-home"
call asset-version 20 "$root/awman" --version || true
printf '%s' "$ready_sandbox" > "$root/ready-claim"
ready_ran=true
timing_begin
if (cd "$root/repo" && timeout --foreground -k 5s "$ready_secs" "$root/awman" ready --agent "$agent" --prepare-only --json < /dev/null > "$logs/ready.stdout" 2> "$logs/ready.stderr"); then ready_exit=0; else ready_exit=$?; fi
timing_end check.ready prepare-only "$ready_exit"
unset AWMAN_HOME
test "$(digest "$root/awman")" = "$asset_now" || { ready_error=asset-changed; exit 1; }
test "$ready_exit" -eq 0 || { ready_error=readiness; exit 1; }
