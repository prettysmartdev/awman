# Unreleased

## New

- **`aw` (agent-wasm) is a built-in agent.** Run it with `--agent aw` in chat, prompts, the TUI and workflows, using a manifest you create with `aw init`. Repository manifests need your approval, and keys are passed with `env()` overlays. aw has no `--plan` or `--auto`, needs an explicit `--yolo`, returns text output, and offers best-effort automation only. See [aw](../03-agent-sessions.md#aw-agent-wasm).

## Removed

- **Docker Sandboxes (`sbx`) runtime.** awman no longer supports Docker Sandboxes. Docker, Apple Containers and the builtin microVM runtime remain. See [Migrating from Docker Sandboxes](../11-runtimes.md#migrating-from-docker-sandboxes).

## Features

- **Owner leases for sessions.** A program that drives awman can hold a session with a short lease and renew it. If it stops renewing, awman kills the session's work and holds the session until the containers are gone, so two owners never work in one session at the same time. See [Session leases](../09-api-and-remote-mode.md#session-leases).
- **Conversations survive a crash.** awman stores an agent's conversation ID as soon as the agent reports it. After a crash you can continue with `--agent-session` and an explicit prompt, if the run's credentials are still the same. If one changed, only that conversation is refused, with `credentials_changed`; command secrets must be sent again within 24 hours. OpenCode 2.x conversations cannot be resumed. See [Resuming after a crash](../03-agent-sessions.md#resuming-after-a-crash).
- **One address for services on your machine.** Agents reach them at `host.awman.internal`, with the ports from the new `network.hostPorts`, on Docker and the builtin runtime. Only the builtin runtime enforces the list. `host_access` in `GET /v1/status` tells the local owner where such a service must listen. See [Services on the host](../11-runtimes.md#services-on-the-host).
- **Prepare the right images.** `agents` on session create names the agents whose images the setup prepares, instead of only the default one. See [Agents](../09-api-and-remote-mode.md#session-agents).

## Improvements

- **The daemon always starts.** A container that does not stop, or a runtime that hangs, no longer keeps the daemon from starting. awman goes on stopping the containers in the background and holds back only the sessions they belong to: their commands show `cleanup_status: "pending"`, and new ones may get `session_cleanup_pending`. See [After a daemon restart](../09-api-and-remote-mode.md#after-a-daemon-restart).
- **Truthful stops.** Stopping an agent has a grace period and one time limit for all of its steps. awman says that an agent is stopped only when the runtime confirmed it, and otherwise says that it is not confirmed. See [Stopping an agent](../11-runtimes.md#stopping-an-agent).

## Fixes

- **Settings profiles unlock themselves.** When a headless run resumes a conversation and ends before the agent confirms it, the [settings profile](../07-configuration.md#agent-settings-profiles) is released once the container is gone, and the earlier conversation is kept. You no longer need `awman agents profile close` for this, unless a cancelled run may still create its container.
- **Settings profiles work with Claude Code's cached feature flags.** A launch with a settings profile no longer fails with "profile cannot preserve restrictive rule" because of a feature flag that Claude Code cached in `~/.claude.json`, or a usage count it keeps there. Your own deny and ask rules are checked as before.

## Upgrade notes

- **Rename a custom agent called `aw`.** The built-in now takes that name, so `.awman/agents/aw.toml` and `~/.awman/agents/aw.toml` are ignored with a warning. Rename the definition and your references before upgrading; awman leaves the files unchanged. See [Custom agents](../15-custom-agents.md#renaming-a-custom-agent-called-aw).
- **Interrupted prompts no longer run again by themselves.** An `exec prompt` or `chat` that was running when the daemon stopped now ends with `execution_lost` instead of starting over after the restart. Send `"on_restart": "rerun"` with the command to get the old behaviour. Workflows still continue from their saved steps.
- **`network.hostPorts` replaces `runtime.builtin.network.hostPorts`.** The old key still works and logs a warning. If one file sets both, the new one counts.
- **Choose a runtime explicitly.** A config file, `AWMAN_RUNTIME_KIND`, `--set runtime.kind=…` or `config set` that names `sbx` or its older spelling `docker-sbx-experimental` is refused with exit code 2 (or a startup dialog in the TUI) before awman starts a runtime. awman never maps the old value to another runtime. Repair your global configuration with `awman config set runtime.kind builtin --global`, or use `docker` or `apple`. The command changes only `runtime.kind`, keeps your other settings and needs no runtime to be installed. It saves the choice without starting it, so an unsupported host reports its problem at the next launch. If `AWMAN_RUNTIME_KIND` is set to a removed value, clear it: the environment overrides every config file.
- **Check platform limits.** `builtin` runs on macOS with Apple Silicon and on Linux x86_64 (GNU/glibc) with read/write access to `/dev/kvm`. It is not available on Intel Macs, Linux arm64, musl or Windows, where `docker` (and, on macOS 26, `apple`) remain available. See [Runtimes](../11-runtimes.md).
- **Sessions do not move.** Changing the runtime does not migrate guest-only state or active conversations. Files, history and credentials that existed only inside a Docker Sandboxes sandbox stay there, and a new launch never reuses an old sandbox.
- **Your old sandboxes and files are left alone.** awman does not delete, stop or modify existing sandboxes, and leaves old awman files in place. `awman clean` no longer lists sandboxes. A sandbox may hold unexported work or credentials: inspect and remove each one you choose with Docker's own `sbx` CLI (`sbx ls`, then `sbx rm <name>`). Do not bulk-prune.
- **Window titles.** Agent windows are labelled `(containerized)` for Docker and Apple Containers and `(microvm)` for builtin; the `(sandboxed)` label is gone.

---

[Back to contents](../contents.md)
