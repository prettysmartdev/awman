#!/usr/bin/env bash
# Stream runner resource observations while an unchanged diagnostic runs.
# Command names only: argv and environment can contain credentials.
set -euo pipefail
log=${1:?usage: diagnostic-run.sh LOG COMMAND [ARGS...]}
shift
[ "$#" -gt 0 ]
mkdir -p -- "$(dirname -- "$log")"
observe() {
    date -u +'%FT%TZ'
    for file in /proc/meminfo /proc/pressure/memory /proc/self/cgroup \
        /sys/fs/cgroup/memory.events /sys/fs/cgroup/memory.max /sys/fs/cgroup/memory.current \
        /sys/fs/cgroup/memory/memory.oom_control /sys/fs/cgroup/memory/memory.failcnt \
        /sys/fs/cgroup/memory/memory.limit_in_bytes /sys/fs/cgroup/memory/memory.usage_in_bytes; do
        if [ -r "$file" ]; then
            printf '%s\n' "$file"
            cat "$file"
        fi
    done
    if [ "$(uname -s)" = Darwin ]; then
        /usr/sbin/sysctl hw.memsize hw.ncpu || true
        if [ -x /usr/bin/vm_stat ]; then
            /usr/bin/vm_stat || true
        fi
    fi
    df -Pk . "${RUNNER_TEMP:-.}" /tmp || true
    # Only this job's generated inputs and coverage output; no argv, secrets,
    # host home scan, Docker requests or cleanup of evidence.
    for directory in target/llvm-cov-target target/coverage-agent-images; do
        if [ -d "$directory" ]; then
            du -sk -- "$directory" 2>/dev/null || true
        fi
    done
    ps -e -o comm=,rss=,stat= | sort -k2,2nr | head -n 12 || true
}
monitor() {
    sleep_pid=
    trap '
        if [ -n "$sleep_pid" ]; then
            kill "$sleep_pid" 2>/dev/null || true
            wait "$sleep_pid" 2>/dev/null || true
        fi
        exit 0
    ' TERM INT
    while :; do
        observe | tee -a "$log"
        sleep 30 &
        sleep_pid=$!
        wait "$sleep_pid"
        sleep_pid=
    done
}
monitor &
monitor_pid=$!
cleanup() {
    kill "$monitor_pid" 2>/dev/null || true
    wait "$monitor_pid" 2>/dev/null || true
}
trap cleanup EXIT
status=0
"$@" || status=$?
cleanup
trap - EXIT
observe | tee -a "$log"
printf 'command_exit=%s\n' "$status" | tee -a "$log"
exit "$status"
