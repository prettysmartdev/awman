#!/bin/sh
# Guest half of the Git index coherence proof (exec::git_index).
#
# The pinned guest image has no Git executable, so this script performs the
# file operations Git itself performs on its index and the host half of the
# test judges the result with real Git:
#
#   read     open the index by its pathname and read it completely
#            (Git: open(2) + read; a failed open is read as an EMPTY index,
#            which is what turns every tracked file into "deleted + untracked")
#   spin N   open the index N times in a row while the host keeps replacing it
#   publish  write <probe>/candidate-<n> to index.lock created exclusively,
#            then rename it over the index (Git's lock-file publication)
#   lock     try to create index.lock exclusively and report busy/acquired
#   exit     finish
#
# Commands arrive as <probe>/cmd-<n> (one line: verb [argument]) and are
# answered by <probe>/ack-<n>. Both sides publish those files by rename, so a
# partial file is never read. The working directory is the checkout.
set -u
probe=${AWMAN_GIT_INDEX_PROBE:?probe directory}

if [ -d .git ]; then
    gitdir=$PWD/.git
else
    # A linked worktree: `.git` is a pointer file to its administrative directory.
    gitdir=$(sed -n 's/^gitdir: //p' .git)
fi
if [ ! -f "$gitdir/HEAD" ]; then
    printf 'FAIL\tgit directory %s is not visible in the guest\n' "$gitdir"
    exit 70
fi
index=$gitdir/index

answer() {
    printf '%s\n' "$2" > "$probe/ack-$1.tmp" && mv "$probe/ack-$1.tmp" "$probe/ack-$1"
}

printf '%s\n' "$index" > "$probe/ready.tmp" && mv "$probe/ready.tmp" "$probe/ready"

n=0
while :; do
    n=$((n + 1))
    waited=0
    while [ ! -f "$probe/cmd-$n" ]; do
        waited=$((waited + 1))
        if [ "$waited" -ge 4800 ]; then
            printf 'FAIL\tno command %s from the host\n' "$n"
            exit 71
        fi
        sleep 0.05
    done
    read -r verb argument < "$probe/cmd-$n"
    case $verb in
    read)
        if cat "$index" > "$probe/out-$n" 2> "$probe/err-$n"; then
            answer "$n" ok
        else
            answer "$n" "error $(cat "$probe/err-$n")"
        fi
        ;;
    spin)
        failures=0
        i=0
        while [ "$i" -lt "$argument" ]; do
            # head exits successfully on an empty/truncated file. Check the
            # bytes as well so those reads cannot count as intact indexes.
            if ! magic=$(head -c 4 "$index" 2>> "$probe/err-$n") || [ "$magic" != DIRC ]; then
                failures=$((failures + 1))
            fi
            i=$((i + 1))
        done
        answer "$n" "spin $argument $failures"
        ;;
    publish)
        if (set -C; cat "$probe/candidate-$n" > "$index.lock") 2> "$probe/err-$n" &&
            mv "$index.lock" "$index" 2>> "$probe/err-$n"; then
            answer "$n" ok
        else
            answer "$n" "error $(cat "$probe/err-$n")"
        fi
        ;;
    lock)
        if (set -C; : > "$index.lock") 2> /dev/null; then
            answer "$n" acquired
        else
            answer "$n" busy
        fi
        ;;
    exit)
        answer "$n" bye
        printf 'git-index-complete\t%s\n' "$n"
        exit 0
        ;;
    *)
        printf 'FAIL\tunknown command %s\n' "$verb"
        exit 72
        ;;
    esac
done
