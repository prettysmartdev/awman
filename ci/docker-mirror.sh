#!/usr/bin/env bash
# Stress runners must prepare public bases before shuffling or CPU contention.
# https://docs.cloud.google.com/artifact-registry/docs/pull-cached-dockerhub-images
# https://docs.docker.com/reference/cli/dockerd/#configuration-reload-behavior
set -euo pipefail
# This is the same explicitly selected engine as the stress suite's grant.
export DOCKER_HOST=unix:///var/run/docker.sock
state="${RUNNER_TEMP:?}/awman-docker-mirror-${GITHUB_JOB:?}-${GITHUB_RUN_ID:?}-${GITHUB_RUN_ATTEMPT:?}"
config=/etc/docker/daemon.json
staged="$config.awman-$GITHUB_RUN_ID-$GITHUB_RUN_ATTEMPT-$GITHUB_JOB"
owner="$GITHUB_RUN_ID/$GITHUB_RUN_ATTEMPT/$GITHUB_JOB"
reload() {
    # SIGHUP reloads registry-mirrors without restarting services or containers.
    sudo systemctl kill --kill-who=main --signal=HUP docker.service
}
install_config() {
    local source=$1 mode=0600 uid=0 gid=0
    if [ -f "$state/original-mode" ]; then
        read -r mode uid gid < "$state/original-mode"
    fi
    sudo install -o "$uid" -g "$gid" -m "$mode" "$source" "$staged"
    sudo mv -- "$staged" "$config"
}
wait_mirrors() {
    local expected=$1
    for attempt in $(seq 1 50); do
        if docker info --format '{{json .RegistryConfig.Mirrors}}' | \
            perl -MJSON::PP -0777 -e '
                open my $f,"<",$ARGV[0] or die $!;
                # Docker serializes its empty Go slice as null on some engines.
                my $want=decode_json(<$f>) // [];my $got=decode_json(<STDIN>) // [];
                s{/$}{} for @$want, @$got;
                exit(JSON::PP->new->canonical->encode($want) ne JSON::PP->new->canonical->encode($got));
            ' "$expected"; then return; fi
        if [ "$attempt" = 50 ]; then
            echo 'Docker did not load the requested registry mirrors' >&2; return 1;
        fi
        sleep 0.1
    done
}
cleanup() {
    if [ ! -e "$state/owner" ]; then return; fi
    [ ! -L "$state" ]
    [ "$(cat "$state/owner")" = "$owner" ]
    if [ -e "$staged" ]; then
        sudo cmp -s "$state/prepared.json" "$staged"
        sudo unlink "$staged"
    fi
    if [ -f "$state/applied" ]; then
        if sudo cmp -s "$state/prepared.json" "$config"; then
            # Explicit [] clears a newly added mirror even on daemon versions
            # that leave removed config keys alone during reload. Then restore
            # the original bytes and ownership without another policy change.
            cargo xtask ci docker-mirror-config --in "$state/original.json" \
                --mirrors "$state/before-mirrors.json" --out "$state/restore.json"
            install_config "$state/restore.json"
            status=0
            reload || status=$?
            if [ "$status" = 0 ]; then wait_mirrors "$state/before-mirrors.json" || status=$?; fi
            if [ -f "$state/original-mode" ]; then
                install_config "$state/original.json"
                sudo cmp -s "$state/original.json" "$config"
            else
                sudo unlink "$config"
            fi
            [ "$status" = 0 ]
        elif [ -f "$state/original-mode" ]; then
            sudo cmp -s "$state/original.json" "$config"
        else
            [ ! -e "$config" ]
        fi
    fi
    rm -rf -- "$state"
}
if [ "${1:-}" = cleanup ]; then cleanup; exit; fi
[ "${1:-}" = prepare ] && [ "$#" = 2 ] || {
    echo 'usage: docker-mirror.sh prepare EVIDENCE_DIR | cleanup' >&2; exit 2;
}
[ ! -e "$state" ] && [ ! -L "$config" ]
[ ! -e "$staged" ] && [ ! -L "$staged" ]
umask 077
mkdir "$state"
printf '%s\n' "$owner" > "$state/owner"
docker info --format '{{json .RegistryConfig.Mirrors}}' > "$state/before-mirrors.json"
if [ -e "$config" ]; then
    [ -f "$config" ]
    original_mode=$(sudo stat -c '%a %u %g' "$config")
    printf '%s\n' "$original_mode" > "$state/original-mode"
    sudo install -o "$(id -u)" -g "$(id -g)" -m 0600 "$config" "$state/original.json"
else
    printf '{}\n' > "$state/original.json"
fi
cargo xtask ci docker-mirror-config --in "$state/original.json" --out "$state/prepared.json"
sudo dockerd --validate --config-file "$state/prepared.json"
touch "$state/applied"
install_config "$state/prepared.json"
reload
perl -MJSON::PP -0777 -ne 'print encode_json(decode_json($_)->{"registry-mirrors"})' \
    "$state/prepared.json" > "$state/prepared-mirrors.json"
wait_mirrors "$state/prepared-mirrors.json"
# Canonical references and the shipped Dockerfiles stay unchanged. Docker
# verifies content digests; the resolved digests are retained with every run.
docker pull busybox:1.36.1
docker pull debian:bookworm-slim
mkdir -p "$2"
docker image inspect busybox:1.36.1 debian:bookworm-slim > "$2/docker-base-images.json"
