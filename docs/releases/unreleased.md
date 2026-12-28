# Unreleased

## Removed

- **Docker Sandboxes (`sbx`) runtime.** awman no longer supports Docker Sandboxes. Docker, Apple Containers and the builtin microVM runtime remain. See [Migrating from Docker Sandboxes](../11-runtimes.md#migrating-from-docker-sandboxes).

## Fixes

- **Settings profiles unlock themselves.** When a headless run resumes a conversation and ends before the agent confirms it, the [settings profile](../07-configuration.md#agent-settings-profiles) is released once the container is gone, and the earlier conversation is kept. You no longer need `awman agents profile close` for this, unless a cancelled run may still create its container.
- **Settings profiles work with Claude Code's cached feature flags.** A launch with a settings profile no longer fails with "profile cannot preserve restrictive rule" because of a feature flag that Claude Code cached in `~/.claude.json`, or a usage count it keeps there. Your own deny and ask rules are checked as before.

## Upgrade notes

- **Choose a runtime explicitly.** A config file, `AWMAN_RUNTIME_KIND`, `--set runtime.kind=…` or `config set` that names `sbx` or its older spelling `docker-sbx-experimental` is refused with exit code 2 (or a startup dialog in the TUI) before awman starts a runtime. awman never maps the old value to another runtime. Repair your global configuration with `awman config set runtime.kind builtin --global`, or use `docker` or `apple`. The command changes only `runtime.kind`, keeps your other settings and needs no runtime to be installed. It saves the choice without starting it, so an unsupported host reports its problem at the next launch. If `AWMAN_RUNTIME_KIND` is set to a removed value, clear it: the environment overrides every config file.
- **Check platform limits.** `builtin` runs on macOS with Apple Silicon and on Linux x86_64 (GNU/glibc) with read/write access to `/dev/kvm`. It is not available on Intel Macs, Linux arm64, musl or Windows, where `docker` (and, on macOS 26, `apple`) remain available. See [Runtimes](../11-runtimes.md).
- **Sessions do not move.** Changing the runtime does not migrate guest-only state or active conversations. Files, history and credentials that existed only inside a Docker Sandboxes sandbox stay there, and a new launch never reuses an old sandbox.
- **Your old sandboxes and files are left alone.** awman does not delete, stop or modify existing sandboxes, and leaves old awman files in place. `awman clean` no longer lists sandboxes. A sandbox may hold unexported work or credentials: inspect and remove each one you choose with Docker's own `sbx` CLI (`sbx ls`, then `sbx rm <name>`). Do not bulk-prune.
- **Window titles.** Agent windows are labelled `(containerized)` for Docker and Apple Containers and `(microvm)` for builtin; the `(sandboxed)` label is gone.

---

[Back to contents](../contents.md)
