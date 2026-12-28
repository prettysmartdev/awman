#!/bin/bash
# The in-image test of a default image (issue #204, part 3).
#
# `cargo xtask images build` runs this inside the image it is about to export,
# as the user and with the environment the image gives the agent. No model
# call and no credential: the offline part runs without any network.
#
# This proves that the image works. It is no security boundary: it runs with
# the image's own bash, find and grep, which an installer could have replaced.
# What must hold against a bad image is checked again from the host, on the
# exported bytes (xtask/src/images/inspect.rs).
#
#   verify.sh offline      user, workspace, tools, no sudo, the agent's version
#   verify.sh installers   npm, pip, uv and rustup install into the home folder
#
# Inputs come from /awman-checks/expect.env, written by xtask:
#   KIND=base|agent  TOOLS="git gh …"  VERSION_CMD="codex --version"  NOTICES=<folder>
# Results go to /tmp/awman-verify/, which the build exports.
set -euo pipefail
# shellcheck disable=SC1091
. /awman-checks/expect.env
out=/tmp/awman-verify
mkdir -p "$out"
fail() { echo "awman image test: $*" >&2; exit 1; }
trap 'echo "awman image test: failed at line $LINENO: $BASH_COMMAND" >&2' ERR

offline() {
  [ "$(id -un)" = awman ] || fail "runs as $(id -un), not awman"
  [ "$(id -u)" != 0 ] || fail "awman is root"
  [ "${HOME:-}" = /home/awman ] || fail "HOME is ${HOME:-unset}"
  [ "$(pwd)" = /workspace ] || fail "working directory is $(pwd)"
  if ! { touch /workspace/.awman-write-test && rm /workspace/.awman-write-test; }; then fail "/workspace is not writable"; fi
  if ! { touch "$HOME/.awman-write-test" && rm "$HOME/.awman-write-test"; }; then fail "$HOME is not writable"; fi
  ! command -v sudo >/dev/null 2>&1 || fail "sudo is installed"
  ! command -v doas >/dev/null 2>&1 || fail "doas is installed"
  if touch /usr/local/bin/.awman-write-test 2>/dev/null; then fail "awman can write to /usr/local/bin"; fi
  # awman has no password, so su and friends lead nowhere.
  pw="$(getent shadow awman 2>/dev/null | cut -d: -f2 || true)"
  case "$pw" in ''|'!'*|'*'*) ;; *) fail "awman has a password" ;; esac
  # Files that run with another user's rights: only the ones Debian ships.
  { find / -xdev -type f -perm /6000 2>/dev/null || true; } | sort > "$out/setuid.txt"
  # The host reads the same list against the exported layers (xtask).
  while read -r f; do
    grep -qxF -- "$f" /awman-checks/setuid-allowed.txt || fail "unexpected setuid or setgid file $f"
  done < "$out/setuid.txt"

  : > "$out/tools.txt"
  for t in $TOOLS; do
    p="$(command -v "$t" 2>/dev/null)" || fail "tool $t is missing"
    echo "$t $p" >> "$out/tools.txt"
  done
  # A few of them have to do real work, not only exist.
  work="$(mktemp -d)"
  ( cd "$work"
    printf '#include <stdio.h>\nint main(void){puts("c");return 0;}\n' > a.c
    gcc a.c -o a && [ "$(./a)" = c ]
    printf '#include <iostream>\nint main(){std::cout<<"cpp\\n";}\n' > a.cc
    g++ a.cc -o b && [ "$(./b)" = cpp ]
    [ "$(python3 -c 'print(1+1)')" = 2 ]
    python3 -m venv v && v/bin/python -c 'import sys; assert sys.prefix != sys.base_prefix'
    [ "$(node -e 'console.log(1+1)')" = 2 ]
    [ "$(echo '{"a":1}' | jq .a)" = 1 ]
    [ "$(printf 'a: 1\n' | yq .a)" = 1 ]
    git init -q r && git -C r -c user.name=t -c user.email=t@example.invalid commit -q --allow-empty -m t
    echo needle > hay && rg -q needle hay && [ "$(fd hay)" = hay ]
    [ "$(sqlite3 :memory: 'select 1+1')" = 2 ]
  ) || fail "a tool in the base does not work"
  rm -rf "$work"
  [ "$(npm config get prefix)" = /home/awman/.local ] || fail "npm prefix is $(npm config get prefix)"
  case ":$PATH:" in *":/home/awman/.local/bin:"*) ;; *) fail "$HOME/.local/bin is not on PATH" ;; esac

  if [ "$KIND" = agent ]; then
    # shellcheck disable=SC2086
    raw="$($VERSION_CMD 2>&1)" || fail "\`$VERSION_CMD\` failed: $raw"
    version="$(printf '%s\n' "$raw" | grep -oE '[0-9]+(\.[0-9]+)+([-+.][0-9A-Za-z.]+)*' | head -n 1 || true)"
    [ -n "$version" ] || fail "\`$VERSION_CMD\` printed no version: $raw"
    printf '%s\n' "$version" > "$out/agent-version"
    printf '%s\n' "$raw" > "$out/agent-version.raw"
  fi
  # The licence texts awman adds are readable, also those from the base.
  for d in /usr/share/licenses/awman-base ${NOTICES:-}; do
    [ -r "$d/README.txt" ] || fail "licence notices are missing in $d"
  done
  echo ok > "$out/offline"
}

installers() {
  npm install -g --no-fund --no-audit is-ci@4.1.0 >/dev/null
  [ "$(command -v is-ci)" = /home/awman/.local/bin/is-ci ] || fail "npm install -g did not land in ~/.local/bin"
  pip install --quiet --no-input six==1.17.0
  python3 -c 'import six, sys; sys.exit(0 if six.__file__.startswith("/home/awman/.local/") else 1)' \
    || fail "pip did not install into ~/.local"
  uv tool install --quiet pycowsay==0.0.0.2
  [ "$(command -v pycowsay)" = /home/awman/.local/bin/pycowsay ] || fail "uv tool install did not land in ~/.local/bin"
  case "$(uname -m)" in x86_64) triple=x86_64-unknown-linux-gnu ;; aarch64) triple=aarch64-unknown-linux-gnu ;; *) fail "architecture $(uname -m)" ;; esac
  curl -fsSL --retry 5 --retry-delay 2 -o /tmp/rustup-init "https://static.rust-lang.org/rustup/dist/$triple/rustup-init"
  chmod +x /tmp/rustup-init
  /tmp/rustup-init -y --profile minimal --no-modify-path >/dev/null 2>&1
  [ "$(command -v cargo)" = /home/awman/.cargo/bin/cargo ] || fail "rustup did not install into ~/.cargo/bin"
  cargo --version >/dev/null
  echo ok > "$out/installers"
}

case "${1:-}" in
  offline) offline ;;
  installers) installers ;;
  *) fail "usage: verify.sh offline|installers" ;;
esac
