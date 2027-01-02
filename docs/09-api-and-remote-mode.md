# API & Remote Mode

awman can be driven over HTTP instead of from an interactive terminal. This guide covers both halves of that:

- **[API mode](#api-mode)** — the daemon's worker feature accepts pushed sessions and commands under `/v1/worker/*`, so scripts, CI pipelines, and HTTP clients can drive them. This half also covers [non-interactive (headless) operation](#non-interactive-headless-operation), which applies to plain CLI use too.
- **[Remote mode](#remote-mode)** — the *client*. `awman remote …` is a thin command-line client for an awman API server, with live log streaming, so you can dispatch work to a build host as if it were local.

You do not need remote mode to use the API (curl works fine), and you do not need to understand the HTTP surface to use `awman remote`. Read whichever half you need.

---

# API mode

API mode is the push side of the daemon's worker feature. Enable the worker feature, start the daemon, then send sessions and commands under `/v1/worker/*` from scripts, CI pipelines, or HTTP clients — no interactive terminal or TUI required.

`awman link` saves a connection to a separate work server; it does not
turn that server into an API target or start pulling jobs. See
[Workers and Work Servers](17-workers-and-work-servers.md).

The API and `awman remote` operate on the **push** side of the worker feature:
clients submit work to an awman daemon under `/v1/worker/*`. Work-server pull
routes also use `/v1/worker/*`, but they are local-listener routes and are not
exposed through the network API. The daemon registers linked servers and runs
pulled leases; `503 pull_disabled` means pull is disabled or draining. See
[Workers and Work Servers](17-workers-and-work-servers.md) for the work-server
protocol and configuration.

A **session** in API mode is conceptually identical to a TUI tab: an isolated workspace bound to a working directory. Commands dispatched to a session (`exec prompt`, `exec workflow`, and the others listed under [Submit a command](#submit-a-command)) execute exactly as they would in a TUI tab — inside a container on the configured runtime, with the same security and isolation guarantees.

Worker sessions, commands, and output are stored under the awman home directory for auditability. The shared SQLite database is stored at
`$AWMAN_HOME/data/awman.db`.

API mode is for request-driven sessions and commands. To hand recurring work to
a group of agents that pick it up on their own, build a [squad](12-squad.md)
instead. Worker and squad are features of one daemon and can run together.

---

## When to use API mode

API mode is useful for:

- CI pipelines that trigger `exec workflow` or `exec prompt` runs and poll for results
- Scripts or tooling that execute workflows and retrieve output programmatically
- Remote integrations where the awman server runs on a build host and clients reach it through a tunnel or proxy
- Audit-heavy environments where a complete durable record of every agent action is required

For single interactive sessions, use `awman chat` instead.

---

## API conventions

These rules hold for every route in the [route tree](#route-tree).

### Versioning and base path

All routes live under `/v1`. `GET /v1/status` reports `protocol: {"api": 1}` and the `capabilities` your server supports, so a client can test for a capability instead of comparing versions.

### Resource IDs

Every ID is a short prefix, an underscore and 32 lowercase hex characters, for example `cmd_e5f6a7b8e5f6a7b8e5f6a7b8e5f6a7b8`. Treat IDs as opaque strings; the prefix tells you what kind of resource it names.

| Prefix | Resource |
|--------|----------|
| `ses_` | Worker session |
| `cmd_` | Command |
| `task_` | Squad task |
| `run_` | Squad run |
| `grant_` | Remembered prerequisite grant |
| `term_` | Daemon terminal |
| `ins_`, `tab_`, `lease_`, `key_` | Engine instance, tab, work lease, or API key identifiers |

An ID that is malformed or has the wrong prefix is answered exactly like an ID that does not exist: `404 not_found`.

### List responses

Every `GET` that returns more than one record answers with an envelope:

```json
{ "items": [ … ], "next_cursor": "eyJ…" }
```

Pass `?limit=` (default 50, maximum 500; `0` or more than 500 is `400 invalid_request`) and `?cursor=` (the previous `next_cursor`). `next_cursor` is `null` on the last page. Cursors are opaque — do not build or parse them; a malformed cursor is `400 invalid_request`.

### Errors

Every error is a JSON body with a human-readable `error` and a stable `code`:

```json
{ "error": "Session 'ses_…' not found", "code": "session_not_found" }
```

Match on `code`. The full code table is under [Error responses](#error-responses). A route whose [feature](#features-and-access) is switched off answers `503 feature_disabled`.

### Times, durations and sizes

- Timestamps end in `_at` and are RFC 3339 UTC with milliseconds: `"2026-11-05T12:34:56.789Z"`.
- Durations are integer milliseconds in fields ending in `_ms` (`uptime_ms`, `interval_ms`).
- Sizes are integer bytes in fields ending in `_bytes`.

(Duration and size *settings* in config files are strings such as `"30s"` and `"4GiB"`; see [Configuration](07-configuration.md).)

### Labels

Sessions and commands accept [labels](#labels). A label key is `<namespace>/<name>` in lowercase `[a-z0-9.-]`; the `awman/` namespace is reserved. Labels stored before this rule stay readable and filterable.

### `GET /v1/status`

```json
{
  "status": "ok",
  "version": "0.14.1",
  "protocol": { "api": 1 },
  "capabilities": ["daemon_features", "network_listener", "api_keys", "health", "trace_propagation", "api_init", "…"],
  "features": {
    "worker": {
      "name": "worker", "state": "on", "enabled_by": "config",
      "max_concurrent_jobs": 2, "running": 1, "queued": 0,
      "oldest_queued_age_ms": null, "restarts": 0, "last_error": null,
      "since_at": "2026-11-06T10:00:00Z"
    }
  },
  "max_concurrent_jobs": 4,
  "pid": 1234,
  "uptime_ms": 12345,
  "agents": ["claude", "codex"],
  "cleanups_pending": 0,
  "snapshots": { "method": "git-refs", "readable": ["git-refs"] },
  "listeners": {
    "local": { "transport": "unix_socket", "address": "/home/u/.awman/data/daemon/api.sock" },
    "network": {
      "default": {
        "enabled": true, "listen": "0.0.0.0:9876", "bound": "0.0.0.0:9876", "error": null,
        "transport": "tls", "features": ["worker"], "api_keys": 2
      }
    }
  }
}

```

`capabilities` (a list of strings) is what the older `features` list used to be; `features` is now an object keyed by feature name holding each feature's state. See [Server health](#server-health).

`cleanups_pending` counts the commands that ended or were queued again while
their containers are [not confirmed gone](#after-a-daemon-restart) yet.

The `api_init` capability means `init` is available through the worker command
route and its structured result includes the files it created, updated, kept
or skipped.

The `api_ready` capability means `ready` is available through the worker
command route. It checks the runtime and Dockerfiles and builds missing images
(`--build` and `--no-cache` work as on the command line), reporting progress as
events; a failed required build ends the command with `error`. Over the API the
default project Dockerfile is created if it is missing and the optional agent
audit is skipped, so `--refresh` is refused: "--refresh is unavailable through
the API because its audit runs an agent outside a command".

The `image_inputs` capability means the daemon's runtime builds images locally
and rebuilds stale project and agent images during session setup and before a command launches (see
[Keeping images fresh](11-runtimes.md#keeping-images-fresh-docker-and-apple-containers)).
It is absent on imported-image runtimes such as `builtin`.

The `workspace_snapshots` capability means that a session can take and start
from [workspace snapshots](#workspace-snapshots). `snapshots` tells how they
are stored: `method` is the one that new snapshots use, and `readable` lists
the methods whose snapshot IDs this awman can use.

The `session_leases` capability means that a session can have an
[owner lease](#session-leases). Check it before you use one: an older awman
ignores `lease` and `lease_epoch` and starts the session or command without any
protection.

<a id="host-access"></a>
**A service on the daemon's machine.** For the local owner, the answer can also have:

```json
"host_access": { "name": "host.awman.internal", "address": "172.17.0.1" }
```

An agent reaches a service on this machine at `name`. The service must listen on
`address`: the gateway of Docker's default bridge, or `127.0.0.1` on the builtin
runtime. The field and the `host_access` capability always come together. Both are
left out when:

- the global [`network.hostPorts`](07-configuration.md#host-ports) is empty;
- the runtime is Apple Containers;
- Docker doesn't answer within a second, or does not run directly on this
  machine (Docker Desktop, a rootless or a remote daemon);
- the request comes with an API key instead of over the owner's local socket.

A restarted runtime can have another address. The answer is never more than a few
seconds old, so ask again before you start a service for a new command. A process on
this machine and every container on that bridge can connect to the address, so the
service must authenticate its callers.

The `lease_image_reuse` capability appears while the daemon's pull worker
reuses content-keyed images across leases; see
[Lease images](17-workers-and-work-servers.md#lease-images-and-the-image-budget).

<a id="image-stale-event"></a>
During setup, the same structured warning appears on the setup event stream as `image_stale`. When a stale image cannot be rebuilt, the command continues on the image it
has and emits an `image_stale` event (also written to the command's output log
as `[image] warning: …`):

```json
{
  "type": "image_stale",
  "data": {
    "build": "build agent image awman-myrepo-claude:latest for 'claude'",
    "image": "awman-myrepo-claude:latest",
    "kind": "agent",
    "agent": "claude",
    "expected_inputs": "<hash of the working tree>",
    "installed_inputs": "<label of the image kept>",
    "reason": "exit code 1: <last line of build output>"
  }
}
```

`kind` is `project` or `agent`. `agent` is present only for agent images,
`installed_inputs` is omitted when the kept image has no inputs label, and
`expected_inputs` is omitted when the build failed before its inputs were read
(for example, a Dockerfile that cannot be used). `reason` is one redacted line
of at most 300 characters.

The `listeners.network` object is keyed by listener name. Each entry reports
the listener's configuration and current bind status.

### Features and access

Each network listener serves only the features listed in its
`daemon.network.listeners.<name>.features` setting and enabled by config.
Ephemeral features remain local. Removing a feature from a listener takes
effect on the next request, including requests on existing connections.
Hidden paths return 404 for every method before key authentication.

The daemon is organised into **features**: `core` (status, config, features, grants), `worker` (sessions, commands and runs driven by clients) and `squad` (scheduled tasks). Each route belongs to one feature, and its path says which: `/v1/worker/…`, `/v1/squad/…`. A feature has a state — `on`, `off`, `draining` (no new work accepted) or `ephemeral` — shown by `GET /v1/features`. On the local listener, routes of a feature that is `off` answer `503 feature_disabled`. Network concealment takes precedence and returns `404 not_found` for features that are not exposed. A recovering feature reports `degraded`; reads remain available and creates answer `503 feature_degraded`.

Two access classes apply:

- **Feature routes** are served on every listener that exposes their feature, to an authenticated client.
- **Owner/local routes** (`/v1/config`, `/v1/config/reload`, `/v1/grants`, `/v1/grants/{id}`) are served only on the owner-authenticated local socket. On the network listener they answer `404 not_found` even with a valid API key, so `awman daemon api config.get` works against a local daemon but not through `--remote`.

---

## Quickstart — copy-pastable examples

These examples use the `default` listener at `127.0.0.1:9876` with TLS.
Configure `daemon.network.listeners.default` and create a named API key as
described in [The daemon](16-daemon.md).

```sh
# 0. Enable worker requests, allow this directory, and start the daemon.
awman config set --global daemon.features.worker.enabled true
awman config set --global daemon.features.worker.push.workDirs.allow "$HOME/my-project"
awman config set --global daemon.network.listeners.default.enabled true
awman config set --global daemon.network.listeners.default.listen 127.0.0.1:9876
awman daemon start --background

# Create a named key locally and capture it once:
KEY=$(awman daemon api keys.create name=build-host --json | jq -r .key)
SERVER=https://127.0.0.1:9876
```

### Local session

A local session binds to a directory that's already on the server's allowlist (configured with `daemon.features.worker.push.workDirs.allow`).

**Using `curl`:**

```sh
# 1. Create a session bound to a workdir
SESSION=$(curl -sk -X POST "$SERVER/v1/worker/sessions" \
  -H "Authorization: Bearer $KEY" \
  -H 'Content-Type: application/json' \
  -d "{\"session_type\":\"local\",\"workdir\":\"$HOME/my-project\"}" | jq -r .id)

# 2. Wait for session setup (it runs `ready`) to finish
until [ "$(curl -sk "$SERVER/v1/worker/sessions/$SESSION" \
  -H "Authorization: Bearer $KEY" | jq -r .setup_status)" = ready ]; do sleep 2; done

# 3. Dispatch a one-shot prompt; the response carries the command_id
CMD=$(curl -sk -X POST "$SERVER/v1/worker/commands" \
  -H "Authorization: Bearer $KEY" \
  -H 'Content-Type: application/json' \
  -d '{"session_id":"'"$SESSION"'","subcommand":"exec prompt","args":["Summarise recent changes"]}' \
  | jq -r .command_id)

# 4. Stream the output until the command finishes
curl -Nsk "$SERVER/v1/worker/commands/$CMD/events" \
  -H "Authorization: Bearer $KEY" \
  | while IFS= read -r line; do
      case "$line" in
        "event: done") break ;;
        data:\ *)      printf '%s\n' "${line#data: }" ;;
      esac
    done

# 5. Close the session
curl -sk -X DELETE "$SERVER/v1/worker/sessions/$SESSION" \
  -H "Authorization: Bearer $KEY"
```

[`POST /v1/worker/runs`](#one-shot-runs) combines steps 1–3 (and optionally 5) into one request.

**Using `awman` itself** (`awman remote` waits for readiness for you):

```sh
# One-time setup so subsequent commands don't need flags
awman config set --global remote.targets.build.url "$SERVER"
awman config set --global remote.targets.build.apiKey "$KEY"
awman config set --global remote.default build

# Start a session (returns once setup is ready) and capture its ID
SESSION=$(awman remote session start --workdir "$HOME/my-project" \
  | awk '/ created via / {print $2}')

# Dispatch the same prompt and stream its output live
awman remote exec prompt "Summarise recent changes" \
  --session "$SESSION" --follow

# Close the session
awman remote session kill "$SESSION"
```

### Capacity saved but not applied

When a command asks to raise the daemon's job capacity and the new limits are written to your global config but the running daemon cannot apply them, the command fails with `capacity_saved_not_applied` (exit code 1, HTTP 409). This is a partial success: the saved limits stay in place and the command itself never started. Run `awman daemon api --raw POST /v1/config/reload`, then retry the original command.

### Remote session (server clones a Git repo)

A remote session asks the server to clone a Git repo under `<API root>/sessions/<session-id>/<repository-folder>`. The clone is deleted when the session is closed.

**Using `curl`:**

```sh
# 1. Create a remote session — the server does the clone for you
SESSION=$(curl -sk -X POST "$SERVER/v1/worker/sessions" \
  -H "Authorization: Bearer $KEY" \
  -H 'Content-Type: application/json' \
  -d '{
    "session_type": "remote",
    "repo_url": "https://github.com/org/my-project",
    "branch": "main"
  }' | jq -r .id)

# 2. Wait for the clone and setup to finish ("failed" means setup failed)
until [ "$(curl -sk "$SERVER/v1/worker/sessions/$SESSION" \
  -H "Authorization: Bearer $KEY" | jq -r .setup_status)" = ready ]; do sleep 5; done

# 3. Run a workflow against the clone
CMD=$(curl -sk -X POST "$SERVER/v1/worker/commands" \
  -H "Authorization: Bearer $KEY" \
  -H 'Content-Type: application/json' \
  -d '{"session_id":"'"$SESSION"'","subcommand":"exec workflow","args":["aspec/workflows/implement-feature.toml","--work-item","0053"]}' \
  | jq -r .command_id)

# 4. Poll status until terminal
while true; do
  STATUS=$(curl -sk "$SERVER/v1/worker/commands/$CMD" \
    -H "Authorization: Bearer $KEY" | jq -r .status)
  echo "status=$STATUS"
  case "$STATUS" in done|error|cancelled) break ;; esac
  sleep 5
done

# 5. Closing deletes the on-server clone
curl -sk -X DELETE "$SERVER/v1/worker/sessions/$SESSION" \
  -H "Authorization: Bearer $KEY"
```

**Using `awman` itself:**

```sh
SESSION=$(awman remote session start --type remote \
  --repo-url https://github.com/org/my-project --branch main \
  | awk '/ created via / {print $2}')

awman remote exec workflow aspec/workflows/implement-feature.toml \
  --work-item 0053 --session "$SESSION" --follow

awman remote session kill "$SESSION"
```

`awman remote session start` does not set `base_ref`, `merge_refs` or `push`; use the HTTP API for those.

---

## One-shot scripted execution (`exec`)

The `exec` subcommand group provides two commands for running agent tasks non-interactively from scripts, CI pipelines, or the API server — without a persistent session or TUI.

### `awman exec prompt [<prompt>]`

Launches an agent container with a pre-supplied prompt. Behaves identically to `awman chat`, except the initial prompt is baked into the launch arguments rather than requiring a live terminal session.

```sh
# Run a single task and exit
awman exec prompt "Fix the failing tests in src/api"

# Non-interactive: agent executes and exits; output goes to stdout
awman exec prompt "Summarise recent changes" --headless

# Use a specific agent and model
awman exec prompt "Refactor the auth module" --agent codex --model gpt-4o

# Send a GitHub issue as the prompt
awman exec prompt --work-item github:84

# Prepend your own context to the issue
awman exec prompt "Security review for: " --work-item github:84

# Full autonomous run
awman exec prompt "Implement caching for the API layer" --yolo --headless
```

A prompt, `--work-item`, or both is required. With both, your text comes first, followed by the resolved work item content ([GitHub and Linear work items](10-github-integration.md)). A reference that cannot be resolved is a hard error.

`exec prompt` accepts the same agent flags as `chat` (`--headless`/`-n`, `--plan`, `--auto`, `--yolo`, `--agent`, `--model`, `--overlay`, `--agent-flag`); host Docker access is `--overlay 'docker()'`, and API requests carrying the removed `--allow-docker` flag get the same migration message as the CLI; see [Agent Sessions](03-agent-sessions.md#flags-common-to-chat-and-other-agent-launching-commands) and the [Command Reference](14-command-reference.md#awman-exec-prompt).

---

### `awman exec workflow <path>` / `awman exec wf <path>`

Runs a workflow file. The work item is optional — when provided, it's used for template variable substitution within the workflow.

```sh
# Run a workflow without a work item
awman exec workflow ./aspec/workflows/implement-feature.toml

# Alias: exec wf
awman exec wf ./aspec/workflows/implement-feature.toml

# Associate a local work item for template variable substitution
awman exec workflow ./aspec/workflows/implement-feature.toml --work-item 0053

# Or fetch a GitHub issue instead
awman exec workflow ./aspec/workflows/implement-feature.toml --work-item github:84

# Or fetch a Linear issue instead
awman exec workflow ./aspec/workflows/implement-feature.toml --work-item linear:ENG-123

# Non-interactive workflow run
awman exec workflow ./aspec/workflows/review.toml --headless
```

Authoring commands such as `awman new spec` and `awman edit spec` run agents and support headless use from the local CLI. A headless edit needs `--prompt` (or `--amend`, which can run without one). Headless creation needs `--title` and `--prompt`, and `new spec --work-item` can use the referenced item's title and body. `--json` implies headless mode. These authoring commands are not exposed through the worker API or `awman remote`; use the local CLI where the Linear credential is available. The interactive `edit spec … --amend` session asks clarifying questions as needed; there is no `--interview` flag.

```sh
awman edit agent custom --headless --prompt "Correct the model setting"
awman edit spec 42 --amend --headless --json
```

See [Editing existing artifacts](03-agent-sessions.md#editing-existing-artifacts).

`exec workflow` and `exec wf` are identical — `wf` is a short alias.

**Work item template variables:** When no `--work-item` is given, prompt templates that use `{{work_item_number}}`, `{{work_item_content}}`, or `{{work_item_section:[Name]}}` are left unexpanded with a warning:

```
warning: workflow prompt references {{work_item_*}} but no --work-item was supplied; placeholders rendered as empty strings
```

With `--work-item <ref>`, awman resolves one work item and substitutes its content and available number or identifier. Bare values follow the effective `workItems.source` for that run; explicit local paths/numbers, GitHub references, Linear identifiers/UUIDs/URLs, HTTP provider IDs and provider URLs select their source directly. With Linear as the default, a bare number such as `42` is rejected; use an identifier such as `ENG-42`. For Linear items, `{{work_item_number}}` expands to the identifier, for example `ENG-123`. A missing, ambiguous, inaccessible, or unfetchable referenced item stops the command before agent launch; there is no local fallback. Dynamic workflows require a work item even when the request otherwise has no template variables. Remote CLI runs forward the reference without resolving it on the client; the server session's effective configuration and server environment control resolution. The receiving server must have `LINEAR_API_KEY`; the remote client key is not forwarded. The key remains outside the agent unless the server's operator separately authorizes it through an agent environment overlay.

### Inline work items

API clients can send an inline work item instead of a `--work-item` argument
in `POST /v1/worker/commands` or `POST /v1/worker/runs`, for an `exec prompt`
or `exec workflow` command. The request uses the `work_item` object:

```json
{
  "subcommand": "exec prompt",
  "args": ["Review the supplied request"],
  "work_item": {
    "title": "Improve import validation",
    "body": "Validate each uploaded record before saving.",
    "id": "request-123"
  }
}
```

`title` and `body` are required nonblank strings; `id` is optional. The body
has a 1 MiB size limit, the title 1024 bytes and the `id` 256 bytes; longer
values are rejected with HTTP 400. The same `id` in a later command keeps the
same work item identity, so a dynamic workflow can resume it. A queued command
whose staged work item has gone missing fails before any container starts; it
never runs without it. Remote `--work-item` references are read with the
server's own `gh` login and provider tokens, so any authenticated API caller can
read issues that identity can see. Inline input is read-only for the run and is available
only to `exec prompt` and `exec workflow`. Sending both `work_item` and a
parsed `--work-item` flag is rejected with HTTP 400. To avoid rejecting prompt
text that happens to contain flag-like words, awman checks parsed command
arguments rather than searching the text.

Remote CLI commands pass the supplied `--work-item` reference through to the
server without resolving it locally. The server uses the remote session's
repository and effective configuration, so bare values use the server's
`workItems.source`, `workItems.dir`, `origin`, and globally trusted provider
settings. The client machine's config and repository do not affect resolution.

Workflow state is saved under `$GITROOT/.awman/workflows/` as `<repo-hash8>-<work-item>-<workflow-name>.json`, or `<repo-hash8>-<workflow-name>.json` without a work item.

All workflow flags (`--worktree`, `--yolo`, `--dynamic`, `--on-existing-worktree`, the prerequisite flags, `--json`, …) are described in [Workflows](05-workflows.md#flags) and listed in the [Command Reference](14-command-reference.md#awman-exec-workflow).

---

## Non-interactive (headless) operation

Both `exec` and the API server run **non-interactively** — without expecting input from a terminal. There are no interactive prompts, dialogs, or pauses for confirmation; the agent runs from start to finish and you observe the result through stdout/stderr or the event stream. This is what makes awman safe to drive from CI/CD pipelines, cron jobs, and scripts.

### Automatic TTY detection

For the one-shot CLI (`awman chat`, `exec prompt`, `exec workflow`), awman checks whether stdin is connected to a terminal and switches to non-interactive mode automatically when it is not:

```sh
# Interactive (TTY detected)
awman chat

# Non-interactive (stdin redirected from a pipe or file)
awman chat < /dev/null

# Non-interactive (explicit flag, even when a TTY is present)
awman chat --headless
```

When a TTY is present and `--headless` is not passed, awman allows interactive features — full-screen agent sessions, PTY passthrough, and terminal resize (SIGWINCH) forwarding. When no TTY is detected, the agent runs in print/batch mode and awman makes no attempt to manage the terminal.

The worker feature runs pushed commands headless by default, regardless of the daemon process's stdin (`daemon.features.worker.push.interaction`): clients drive it over HTTP and receive updates through the event stream, so there is no terminal to manage.

### Parallel agents in interactive CLI mode

`exec workflow` can run more than one step at once when the workflow's steps are independent (see [Parallel workflows](05-workflows.md#parallel-workflows)). In command mode, running multiple agents at once with a real terminal attached would normally mean several containers writing to your terminal at the same time. Instead, when stdout is a TTY and more than one step is running, awman activates a lightweight status chrome:

- The bottom row of the terminal is reserved for a status line: `[N agents running | showing: <step_name> | Ctrl-S: switch]`
- The rest of the terminal shows the output of whichever step is currently "showing" (the **focused** step)
- Press **Ctrl-S** to cycle the focused step; the display switches to that step's output and the status line updates
- A stuck focused step (no output for 30 seconds) gets a `⚠` prefix on its name in the status line

This chrome is deliberately minimal — a single reserved status row, not a full UI — and only appears when there is something to arbitrate between. With a single running step, or when stdout is not a TTY (redirected to a file, piped, or `--headless`), awman falls back to plain sequential passthrough exactly as described above. In that non-interactive case, if a workflow launches more than one step in parallel, awman prints a warning that step output will interleave without any chrome to separate it, since there is no terminal to reserve a status row on.

### The `--headless` / `-n` flag

Force non-interactive mode even when a TTY is available. Useful for:

- Testing how a workflow behaves headlessly without leaving your terminal.
- Scripting awman commands inside a shell script you happen to be running interactively.
- Environments with a quirky terminal where TTY detection is unreliable.

### Yolo mode in headless contexts

`--yolo` works without a terminal, and its stuck detection keeps unattended runs from stalling: when a step produces no output for the stuck timeout (`agents.stuckTimeout`, default `30s`), a 60-second countdown starts, reported on stderr every 10 seconds, and the step advances when it expires. Without `--yolo`, silence only produces a warning: the step runs until its agent exits, and that exit code decides its result.

A setup or teardown [`on_failure` agent](05-workflows.md#step-remediation-with-on_failure) that reports its status is stopped 10 seconds after it reports `done`, in every headless run, and the failed step is then retried. With `--yolo`, one that does not report is also stopped after 90 seconds without output (30 seconds of silence, then the 60-second countdown); without it, a quiet agent is left to finish.

```sh
# CI: no explicit --headless needed; awman detects the headless context
awman exec workflow aspec/workflows/feature-impl.toml --work-item 0042 --yolo
```

The API applies the same `yolo` auto-advance behavior as the CLI.

### Error handling and exit codes

When something fails in a non-interactive run, awman:

1. **Prints error details to stderr** — step name, error code, and any container output.
2. **Exits non-zero** — so CI/CD detects the failure and stops the pipeline.
3. **Does not attempt interactive recovery** — no retry prompts, no manual intervention.

This makes results easy to integrate: check the exit code and act on it. All output goes to stdout (step output, status messages) and stderr (errors, yolo countdown), so you can capture and redirect freely:

```sh
awman exec workflow workflow.toml --yolo > workflow.log 2>&1
```

### Host settings copy limits in automation

An agent's host settings are copied into each session up to 128 MiB and 5,000 entries per settings directory by default. Unattended runs (`--headless`, `--json`, the HTTP API, workers, squad runs and queued jobs) never ask what to do about a directory over the limit and never raise a limit or exclude a path themselves, whatever `--yes`, yolo or auto-approval says. The launch fails before any agent starts with **exit code 2** and code `host_settings_budget_exceeded` (HTTP 409 over the API). The `--json` CLI prints `error`, `code` and `details`; an API command's `result.failure` carries the same `code` and `details`.

`details` names the agent and settings root, the exceeded `dimension` (`bytes` or `entries`), the `limit` with its `limit_key` and `limit_source` layer, what was observed (`observations_complete` says whether that is exact or a lower bound), the effective `policy`, a bounded `inventory` when available, and a `remediation` object of argument arrays you can run:

```json
"remediation": {
  "raise_limit": ["awman", "exec", "prompt", "--agent", "codex", "--set", "agents.hostSettings.overrides.codex.maxBytes=256MiB"],
  "exclude": ["awman", "exec", "prompt", "--agent", "codex", "--set", "agents.hostSettings.overrides.codex.exclude=<path>"],
  "save": ["awman", "config", "set", "agents.hostSettings.overrides.codex.maxBytes", "256MiB"]
}
```

At the maximum limit, `raise_limit` is empty and `save` shows how to save exclusions. If you already have 64 exclusions, replace `<reviewed-list>` with the complete list you want to keep, up to 64 paths. Review it before running the command.

Remediation repeats only the command path, `--agent` and the `--set` assignment; it never contains your task, other values or file contents. Replace `<path>` with a HOME-relative path you have decided to leave out, and keep any entries already in the list, since a list replaces lower ones. Excluded paths are not copied, which can remove plugins, policy or credentials from the session. You can instead set the keys in config for the scope you want; see [Host settings limits](07-configuration.md#host-settings-limits).

Only the host owner's CLI/TUI invocation or local frontend relay can supply these `--set` values. Remote, API and queued callers, including workers on the local listener, receive `invalid_request` if they supply `agents.hostSettings*` overrides. The host owner configures the policy before admitting a job. Other copy failures keep their own class: a refused entry or an I/O failure exits 1, a cancel exits 130.

### Terminal-dependent agents

An agent that needs full-screen terminal control (e.g. an interactive editor) requires a real TTY and cannot run headlessly. Either refactor the workflow to avoid full-screen features, run it on a machine with a terminal, or provide a virtual TTY (tmux/screen) inside the container — rarely needed.

### Headless runs on the builtin runtime

Headless, CI, and API-server runs support `runtime.kind = "builtin"` on macOS on Apple Silicon and Linux x86_64 with KVM, with these differences:

- The host must expose its hypervisor: Hypervisor.framework on Apple Silicon, or read/write access to `/dev/kvm` on Linux x86_64. Use the corresponding `awman-macos-arm64` or `awman-linux-amd64` binary. No Docker daemon is needed to run agents, but images must be available: run `awman ready` (with a configured `runtime.builtin.imageSource`) as a setup step. Unless `runtime.builtin.builder.enabled` is set with a local source, a launch whose image is missing fails with build-and-import instructions; workflow preflight and squad never build.
- Each session's microVM lives and dies with the awman process that launched it. Under `awman daemon start`, that is the daemon; stopping the server stops the VMs it launched.
- `awman ready --json` includes an `image_source` entry when images were imported.

See [Runtimes: Builtin microVM](11-runtimes.md#builtin-microvm-experimental).

---

## Running the API server

API requests are handled by the daemon's worker feature. Enable it, configure
its working-directory allowlist, and start the daemon:

```sh
awman config set daemon.features.worker.enabled true
awman config set daemon.features.worker.push.workDirs.allow "$HOME/my-project"
awman daemon start --background
awman daemon status
```

The daemon always provides an owner-only local listener for local clients.
Remote HTTP access uses a named TLS network listener configured under
`daemon.network.listeners.<name>`. See [The daemon](16-daemon.md) for listener
setup and security. Local clients use the owner-only listener when no remote
target is selected.

Use `awman daemon stop` for a graceful drain, or `awman daemon stop --now` to
cancel running worker and squad jobs before stopping. Read output with
`awman daemon logs` or follow it with `awman daemon logs --follow`.

## Authentication

The network listener requires a named API key on every request. The local
owner-only listener uses operating-system ownership and does not use a bearer
key. Keys are created, listed, and revoked through `awman daemon api`; only
creation returns plaintext key material, and that key is shown once. See [The
daemon](16-daemon.md#local-listener-and-api-management) for key creation and
rotation.

### Network API keys

Create a named key through the daemon's local API client. The returned key is
shown once; `keys.list` never returns key material:

```sh
awman daemon api keys.create name=build-host
awman daemon api keys.list
```

To rotate a key, create a replacement, update the clients, then delete the
previous key by its `key_…` ID:

```sh
awman daemon api keys.delete id=key_…
```

HTTP clients authenticate with `Authorization: Bearer <key>`. Network API
requests require a named API key. The local owner-only listener does not need
a key.

---

## Working directory allowlist

The server maintains a strict allowlist of working directories. Any session creation request that specifies a path not on the allowlist is rejected with HTTP 403.

There are two kinds of entry:

- **Workdirs** name one directory each. Source: `daemon.features.worker.push.workDirs.allow` in the global config (`$AWMAN_HOME/config.json`).
- **Roots** name a directory that *contains* repositories. Source: `daemon.features.worker.push.workDirs.roots` in the global config. A request is accepted when its `workdir` is a repository cloned **directly** beneath a root — so a client can clone `/srv/repos/app` and create a session on it without restarting the server.

A request is allowed if it matches any workdir entry or any root.

```sh
awman config set --global daemon.features.worker.push.workDirs.roots "/srv/repos,/home/user/projects"
```

A directory under a root is accepted only when all of these hold:

1. It is a direct child of the root — not a grandchild, and not the root itself.
2. It is its own Git root (its top-level directory is the child itself, not a parent repository).
3. Its `.git` is a real directory. A linked worktree (where `.git` is a file) or a symlinked `.git` is refused.

A refused request returns HTTP 403 with a message naming the rule that failed and the path as submitted. Use `GET /v1/worker/workdirs` for the effective allowlist.

A root must not be a Git repository or lie inside one: starting the server with one exits with code 2 and suggests `daemon.features.worker.push.workDirs.allow` for a single repository. This condition is checked again on requests, including for roots that appear after startup. Git discovery errors refuse the root. Exact workdir entries must not contain a root or its ancestors: such a mount would let one session replace another session's checkout directory. Roots must remain host-owned.

Every path is resolved to its canonical form (symlinks resolved, trailing slashes stripped) via `std::fs::canonicalize`. Roots are re-resolved on every request, so a root created after startup works. If a root does not exist at startup, a warning is logged and it remains configured for later requests. Exact workdir entries must already exist. Background startup preserves absolute paths and the invoking working directory, including when relative entries are read again from global config.

To see the current allowlist over HTTP:

```sh
curl https://localhost:9876/v1/worker/workdirs
```

```json
{
  "items": [
    { "path": "/home/user/my-project", "kind": "allow" },
    { "path": "/home/user/other-project", "kind": "allow" },
    { "path": "/srv/repos", "kind": "root" }
  ],
  "next_cursor": null
}
```

`kind` is `allow` for an exact working directory and `root` for a directory that contains repositories.

---

## Job Queue

The worker feature uses a per-session FIFO queue to serialize command execution. When you submit a command via `POST /v1/worker/commands`, it is enqueued immediately and returns with a `command_id`. A pool of worker tasks processes the queue: each worker claims one queued command at a time and executes it, then claims the next one.

- **One command per session at a time**, in submission order, so commands in a session don't interfere with each other.
- **Concurrency across sessions**: the daemon shares a default capacity of eight concurrent jobs across enabled features. Set the shared cap with `daemon.maxConcurrentJobs`; see [Configuration](07-configuration.md#reference-all-keys).
- **Submission does not wait for execution**: a valid command for a ready session is enqueued with HTTP 202. `POST /v1/worker/commands` returns 409 if the session is closing or its setup is not ready; `POST /v1/worker/runs` can queue its command during setup.

Track progress with `GET /v1/worker/commands/{id}`, or inspect a session's queue depth, running command and recent completions with [`GET /v1/worker/sessions/{id}/queue`](#get-session-queue-status).

### Target-issued project admission

Queued jobs in a named project require a one-use admission issued by the
target that owns the project. When `awman remote session start` or
`awman remote exec prompt` runs from a named project tab, awman asks the target
to admit the project binding and prompt. The target resolves the project and
repositories from its own approved project record; the client does not send
host paths, mount permissions, image identities, or configuration. The target
then queues one headless prompt job against the admitted session.

Admission is owner-local: only the authenticated owner using the target's
local listener can issue or revoke it. API-key callers cannot adopt project
admission, and the network listener does not grant this authority. The target
project and binding must exist and remain approved and authorized there.
Admission expires at the earlier of 24 hours after issue or its queue deadline.
It can be used once for the sealed session and prompt; replay is refused. An
admission that has started is not automatically retried after an uncertain
failure or restart. Revoking an admission that has not started takes effect
immediately; revoking a started one stops its next check from passing (the
response says `"effective": "next_checkpoint"`) but does not stop a running
agent. A finished admission cannot be revoked.

This supports only a single first-party, headless `exec prompt` job using a
target-prepared immutable image, with credential delivery disabled. The job
runs the agent the project was admitted for, with the same mode defaults as any
other worker job (`--yolo` unless the agent has no equivalent). The target
refuses workflows and workflow pools, custom agent definitions, API-key
adoption, secrets or provider credentials, selected project skills or
explicitly requested global skills, host agent settings or native host state,
environment and directory overlays, and configuration that cannot be frozen
and rechecked. "Selected project skills" means the
[setup folder](03-agent-sessions.md#which-repository-folder-is-used) chosen for
the admitted agent. Skill folders the agent could only discover in a repository
do not cause a refusal. A queued job delivers no skills, so it reports no
[skill collisions](03-agent-sessions.md#skill-collisions-and-warnings).
Changes to project settings, bindings or the prepared image
before execution invalidate the admission. Unsupported
runtime or binding changes are refused too. Ordinary worker command
submissions without project admission cannot run a named-project job. Windows
named projects and WSP project leases remain unsupported.

---

## HTTP API

All endpoints speak JSON. All requests and responses are logged at `INFO` level or above.

Network requests must include the key in the `Authorization: Bearer <key>` header. See [Authentication](#authentication) for details.

### Base URL

```
https://localhost:<port>/v1        # TLS-only network listener
```

The default TLS cert is self-signed (stored under `<data-home>/data/daemon/tls/`, where data home is `$AWMAN_HOME`, then `$XDG_DATA_HOME/awman`, then `~/.awman`), so HTTP clients will reject it unless you tell them not to. For local testing with curl:

```sh
# Easiest: skip verification (acceptable for loopback)
curl -k https://localhost:9876/v1/status -H "Authorization: Bearer $KEY"

# Stricter: pin the self-signed cert as the only trusted CA
curl --cacert ~/.awman/data/daemon/tls/cert.pem https://localhost:9876/v1/status \
  -H "Authorization: Bearer $KEY"
```

Substitute your data home in the certificate path when using `AWMAN_HOME` or `XDG_DATA_HOME`. Every `curl` example in the rest of this document elides `-k`/`--cacert` for brevity; add one of the two flags above to any of them when running against the default HTTPS server.

### Route tree

This is the complete route table. Request and response details for the worker push routes follow in the sections below. The pull management routes are local-only and are not exposed on the network listener.

| Method | Path | Feature | Access | Purpose |
|--------|------|---------|--------|---------|
| `GET` | `/v1/health` | core | unauthenticated | Health check |
| `GET` | `/v1/keys` | core | owner/local | List named API keys |
| `POST` | `/v1/keys` | core | owner/local | Create a key, shown once |
| `DELETE` | `/v1/keys/{id}` | core | owner/local | Revoke a key |
| `PATCH` | `/v1/features/{feature}` | core | owner/local | Enable or disable an ephemeral feature |
| `GET` | `/v1/status` | core | feature | Daemon status, capabilities, feature states |
| `GET` | `/v1/terminals` | core | owner/local or feature | List visible terminal records |
| `GET` | `/v1/terminals/{id}` | core | owner/local or feature | Read a terminal record or open its WebSocket |
| `GET` | `/v1/config` | core | owner/local | Masked effective configuration and where each value comes from |
| `POST` | `/v1/config/reload` | core | owner/local | Validate config files and apply live settings |
| `GET` | `/v1/features` | core | feature | List feature states |
| `GET` | `/v1/features/{feature}` | core | feature | One feature's state |
| `GET` | `/v1/grants` | core | owner/local | List remembered prerequisite grants |
| `DELETE` | `/v1/grants/{id}` | core | owner/local | Delete a grant (`204`) |
| `GET` | `/v1/worker/workdirs` | worker | feature | Allowlisted working directories and roots |
| `GET` | `/v1/worker/sessions` | worker | feature | List sessions (`status`, `setup_status`, `label` filters) |
| `POST` | `/v1/worker/sessions` | worker | feature | Create a session |
| `GET` | `/v1/worker/sessions/{id}` | worker | feature | Session detail, including `setup_status` / `setup_error` |
| `DELETE` | `/v1/worker/sessions/{id}` | worker | feature | Close a session |
| `GET` | `/v1/worker/sessions/{id}/queue` | worker | feature | Queue depth, running command, recent completions |
| `GET` | `/v1/worker/commands` | worker | feature | List commands (`session_id`, `status`, `label` filters) |
| `POST` | `/v1/worker/commands` | worker | feature | Submit a command (enqueued) |
| `GET` | `/v1/worker/commands/{id}` | worker | feature | Command record and structured `result` |
| `POST` | `/v1/worker/commands/{id}/cancel` | worker | feature | Cancel a queued or running command |
| `GET` | `/v1/worker/commands/{id}/events` | worker | feature | Server-Sent Events stream; `?format=json` for a snapshot |
| `GET` | `/v1/worker/commands/{id}/workflow` | worker | feature | Workflow state |
| `GET` | `/v1/worker/commands/{id}/outputs` | worker | feature | List files the agent wrote under `/awman/output` |
| `GET` | `/v1/worker/commands/{id}/outputs/{*path}` | worker | feature | Download one output file |
| `GET` | `/v1/worker/commands/{id}/context_changes` | worker | feature | Files the command added, modified or deleted in its repo context |
| `GET` | `/v1/worker/commands/{id}/context` | worker | feature | List the workflow scratch notes of a command |
| `GET` | `/v1/worker/commands/{id}/context/files/{*path}` | worker | feature | Download one workflow scratch note |
| `GET` | `/v1/contexts/{key}` | core | feature | List the files of a keyed repo context |
| `GET` | `/v1/contexts/{key}/files/{*path}` | core | feature | Download one keyed context file |
| `PUT` | `/v1/contexts/{key}/files/{*path}` | core | feature | Create or replace one keyed context file |
| `DELETE` | `/v1/contexts/{key}/files/{*path}` | core | feature | Delete one keyed context file (`204`) |
| `POST` | `/v1/worker/runs` | worker | feature | Create a session and run a command in one request |
| `PUT` | `/v1/worker/sessions/{id}/lease` | worker | owner/local | Get, renew or take over the session's lease |
| `DELETE` | `/v1/worker/sessions/{id}/lease` | worker | owner/local | Release the lease (`?epoch=`); its work stops |
| `POST` | `/v1/worker/sessions/{id}/snapshots` | worker | owner/local | Take a snapshot of the session's workspace |
| `GET` | `/v1/worker/sessions/{id}/snapshots/{snapshot}` | worker | owner/local | State of a snapshot; `wait_ms` waits for the final one |
| `POST` | `/v1/worker/snapshots/release` | worker | owner/local | Remove workspace snapshots that are no longer needed |
| `GET` | `/v1/worker/servers` | worker | owner/local | List configured work server status |
| `GET` | `/v1/worker/servers/{name}` | worker | owner/local | Read one configured work server status |
| `GET` | `/v1/worker/queue` | worker | owner/local | List eligible work server items; `limit` and `cursor` page the response |
| `POST` | `/v1/worker/queue/{item_id}/claim` | worker | owner/local | Claim an item and run it in the daemon |
| `POST` | `/v1/worker/leases/{id}/checkout` | worker | owner/local | Prepare a matching-origin checkout worktree for a foreground pick |
| `POST` | `/v1/worker/leases/{id}/events` | worker | owner/local | Forward foreground lease events |
| `POST` | `/v1/worker/leases/{id}/terminal` | worker | owner/local | Exchange foreground terminal frames with the lease holder |
| `POST` | `/v1/worker/leases/{id}/result` | worker | owner/local | Report the foreground lease result |
| `GET` | `/v1/worker/leases` | worker | owner/local | List recorded worker leases |
| `GET` | `/v1/worker/leases/{id}` | worker | owner/local | Read one recorded worker lease |
| `POST` | `/v1/worker/leases/{id}/release` | worker | owner/local | Release an active work server lease |
| `GET` | `/v1/squad/tasks` | squad | feature | List tasks (`?name=` filter) |
| `POST` | `/v1/squad/tasks` | squad | feature | Create a task |
| `GET` | `/v1/squad/tasks/{id}` | squad | feature | Task detail |
| `PATCH` | `/v1/squad/tasks/{id}` | squad | feature | Edit a task; `{"paused": true\|false}` pauses and resumes |
| `DELETE` | `/v1/squad/tasks/{id}` | squad | feature | Delete a task (`204`) |
| `GET` | `/v1/squad/tasks/{id}/workflow` | squad | feature | The task's workflow |
| `POST` | `/v1/squad/tasks/{id}/runs` | squad | feature | Trigger a run now |
| `GET` | `/v1/squad/tasks/{id}/runs` | squad | feature | Run history (`?status=`, `limit`, `cursor`) |
| `POST` | `/v1/squad/runs/{id}/cancel` | squad | feature | Cancel a run |
| `GET` | `/v1/squad/env` | squad | feature | Names and digests of the persisted environment (never values) |
| `PUT` | `/v1/squad/env` | squad | feature | Merge values into the persisted environment |
| `DELETE` | `/v1/squad/env` | squad | feature | Clear the persisted environment |
| `GET` | `/v1/engine/instances` | engine | owner/local | List engine instances (repeat `annotation=key=value` to filter) |
| `POST` | `/v1/engine/instances` | engine | owner/local | Reserve an instance for a TUI to attach to |
| `GET` | `/v1/engine/instances/{id}` | engine | owner/local | One instance with its frontends and tabs |
| `PATCH` | `/v1/engine/instances/{id}` | engine | owner/local | Merge annotations (an empty value removes a key) |
| `DELETE` | `/v1/engine/instances/{id}` | engine | owner/local | Quit an instance |
| `GET` | `/v1/engine/instances/{id}/tabs` | engine | owner/local | List an instance's tabs |
| `GET`, `PATCH` | `/v1/engine/instances/{id}/tabs/{tab}` | engine | owner/local | Read a tab, or merge its annotations |
| `GET` | `/v1/engine/instances/{id}/dialogs` | engine | owner/local | Dialogs waiting for an answer |
| `POST` | `/v1/engine/instances/{id}/dialogs/{dialog_id}/answer` | engine | owner/local | Answer a pending dialog (`409 dialog_answered` if someone already did) |
| `POST` | `/v1/engine/instances/{id}/ui_requests` | engine | owner/local | Ask the instance to open or close a tab, change focus, and so on |
| `GET` | `/v1/engine/instances/{id}/frontend` | engine | owner/local | WebSocket a TUI attaches through |

### Engine routes

The `/v1/engine/*` routes belong to the daemon's engine feature, which hosts [TUI instances](19-engine-and-frontends.md). The TUI attaches through the owner-only local socket or named pipe. The engine feature can be selected on a named network listener only when it binds to a loopback address. These routes are not reachable through `awman remote`. From the command line, use `awman daemon api instances.list`, `instances.get`, `dialogs.list`, `dialogs.answer` and `ui.request`. Routes for an engine that is off answer `503 feature_disabled`.

**The Squad instance.** With the squad feature running, `instances.list` on the local socket includes one extra row marked `resident: true`: the shared Squad instance, whose tabs are the permanent dashboard and one workflow tab per task run in progress. `GET /v1/status` reports its ID as `features.squad.detail.squad_instance_id` (absent when squad isn't running). It is a daemon singleton: every TUI shows the same tabs, it cannot be deleted or quit (`instance_resident`), it accepts no typed commands or user-opened tabs, and closing the dashboard is refused with `tab_not_closable`. A `ui.request` that closes a run's tab stops that run for every attached frontend. API keys and network listeners never see this instance. Local frontends attach with an access level: `read-only` frontends are refused every mutating request (`control_read_only`), and a frontend scoped to one tab is refused anything that names another (`control_out_of_scope`). Terminals of a Squad run keep their `task_`/`run_` ownership, so `GET /v1/terminals?owner_id=task_…` and `awman attach task_…` work as before, and remote input stays off for them.

Squad task and run bodies use `snake_case` fields; a task's interval is `interval_ms` and must be a multiple of 1000. Unlisted routes answer `404 not_found`.

The route tree is served by the daemon worker, squad, and core features; a route for a feature the process does not run answers `503 feature_disabled`.

### Daemon terminals

`GET /v1/terminals` lists terminals visible to the caller, newest first. Use
`owner_id=cmd_…`, `run_…`, `tab_…`, `lease_…`, or `task_…` to filter by owner;
`task_` selects its active squad run. `limit` and `cursor` use the standard
list envelope. Finished records remain listed while their owner remains
available. `GET /v1/terminals/{id}` returns one record. A malformed ID returns
`404 terminal_not_found`; a well-formed terminal ID that is unknown or has
expired returns `410 terminal_gone`.

Terminal records include the owner, feature, source (phase and workflow step
when present), agent/model, attempt, dimensions, open/exited state, and exit
code. These routes are served, but the current daemon does not register its
PTYs with the terminal hub, so live daemon lists may be empty and attach may
find no terminal. The worker event stream remains available for headless
commands.

To view a terminal, upgrade `GET /v1/terminals/{id}` to WebSocket and negotiate
the required `awman.terminal.v1` subprotocol. Frames are JSON text; byte fields
use padded standard base64. The server sends `snapshot`, `output`, `resize`,
`exit`, `lagged` (followed by a fresh snapshot), or `error` frames. Clients
send `take_control`, `input`, `resize`, and `detached` frames. A read-only
viewer never receives input control or resizes the PTY. The first viewer to
take the input grant controls it until detach or disconnect; the terminal
returns to its configured default size then.

```json
{"type":"snapshot","cols":120,"rows":40,"screen":"G1s/MjVs…"}
{"type":"output","bytes":"aGk="}
{"type":"take_control"}
{"type":"input","bytes":"bHMNCg=="}
{"type":"resize","cols":100,"rows":30}
{"type":"detached","reason":"user"}
```

If another viewer holds the grant, the server sends an `error` frame with
`code: "control_held"`. A read-only viewer may still watch output; attempted
input or resize is refused with `input_not_allowed`. Input waiting for an
agent that is not reading is limited to 256 KiB; beyond that an `input` frame
is refused whole with `input_backpressure` (the holder keeps control and can
retry). Resize requests are limited to 1000 columns by 500 rows; larger
values are clamped.

Permissions are re-checked live. Turning off `daemon.terminal.remoteInput`
(or no longer serving the owner's feature on the network listener) releases
a network viewer's input grant at its next `input`, `resize`, or
`take_control`, which are then refused with `input_not_allowed`. A network
viewer whose terminal is no longer served is disconnected with close code
1008.

Local socket access follows the local owner's permissions. Network access
uses the same bearer-key authentication as worker command events. Network
input requires both `daemon.terminal.remoteInput=true`, the command's
`allow_remote_input` permission, and an `x-awman-actor` header naming the
viewer. Local viewers may request control unless they connect read-only.
Set `"allow_remote_input": true` when submitting a command through
`POST /v1/worker/commands` or the command part of `POST /v1/worker/runs` to opt in.
It defaults to `false`, is persisted with the command, and is returned on the
command record. Both this permission and `daemon.terminal.remoteInput` must
allow input. A read-only WebSocket uses `?read_only=true`; it can never take control.

Terminal lifecycle and viewer events are written to the owning command's
event stream when it has one, or the squad run's `events.log`. `terminal_opened` and `terminal_closed` carry
the terminal ID and opening details or exit code; `terminal_control` carries
the holder and annotations (an empty holder means control was released), and
`terminal_viewer_detached` carries the detach reason and annotations.
Keystrokes are never logged. Agent OSC 7501 reports appear as
`program_status` events with `state` (`idle`, `working`, `done`, `blocked`, or
`error`) and optional `kind`, `progress`, `msg`, and `app`. A status clear has
no event. The advertised `agent_status` capability indicates support for
these reports.

The typed `interaction` request field chooses `interactive` PTY mode or
`headless` piped mode for pushed worker jobs. It must agree with any
`--interactive` or `--headless` flag in `args`; disagreement returns HTTP 400
`invalid_request`. When the request's mode differs from
`daemon.features.worker.push.interaction`, the server returns HTTP 400
`interaction_override_refused` unless
`daemon.features.worker.push.allowOverride=true`. Asking for the configured
mode is always allowed, and a refused request is not queued.

### `awman daemon api`

`awman daemon api` calls these routes from the command line without writing curl.

```
awman daemon api <action> [key=value]... [--json]
awman daemon api --list
awman daemon api --raw <METHOD> </v1/path> [--data <json>|@file|-] [--json]
```

**Where it connects.** With no `--remote` and no `remote.default`, it talks to the daemon over its owner-only local socket or named pipe described by `<data>/daemon/server.json`; no API key is needed, and this is the only transport that reaches owner-only routes. With `--remote <target>` or a `remote.default`, it connects over HTTPS to that [remote target](#remote-client-configuration) with the target's API key.

**Output.** Without `--json` the response is printed as a small key/value summary; with `--json` the body is printed as returned.

**Actions.** `awman daemon api --list` prints this table and the route each action calls.

| Action | Arguments | Route |
|--------|-----------|-------|
| `status` | — | `GET /v1/status` |
| `config.get` | — | `GET /v1/config` |
| `config.reload` | — | `POST /v1/config/reload` |
| `features.list` | `limit=`, `cursor=` | `GET /v1/features` |
| `features.get` | `feature=` | `GET /v1/features/{feature}` |
| `grants.list` | `limit=`, `cursor=` | `GET /v1/grants` |
| `grants.delete` | `id=grant_…` | `DELETE /v1/grants/{id}` |
| `sessions.list` | `status=`, `setup_status=`, `label=`, `limit=`, `cursor=` | `GET /v1/worker/sessions` |
| `sessions.get` | `id=ses_…` | `GET /v1/worker/sessions/{id}` |
| `sessions.delete` | `id=ses_…` | `DELETE /v1/worker/sessions/{id}` |
| `commands.list` | `session_id=`, `status=`, `label=`, `limit=`, `cursor=` | `GET /v1/worker/commands` |
| `commands.get` | `id=cmd_…` | `GET /v1/worker/commands/{id}` |
| `commands.cancel` | `id=cmd_…` | `POST /v1/worker/commands/{id}/cancel` |
| `tasks.list` | `name=`, `limit=`, `cursor=` | `GET /v1/squad/tasks` |
| `tasks.get` | `id=task_…` | `GET /v1/squad/tasks/{id}` |
| `tasks.delete` | `id=task_…` | `DELETE /v1/squad/tasks/{id}` |
| `runs.list` | `id=task_…`, `status=`, `limit=`, `cursor=` | `GET /v1/squad/tasks/{id}/runs` |
| `runs.cancel` | `id=run_…` | `POST /v1/squad/runs/{id}/cancel` |
| `jobs.cancel` | `id=cmd_…` or `id=run_…` | the cancel route for that ID's prefix |

Creating sessions, commands and tasks stays with `awman remote` and `awman squad`.

**Compositions.** Some actions are repeated calls, and each is reproducible with `--raw`:

| Composition | What it does | Equivalent |
|-------------|--------------|------------|
| `jobs.cancel feature=worker` | Cancel every running command | `--raw GET '/v1/worker/commands?status=running'`, then `--raw POST /v1/worker/commands/<id>/cancel` for each item (follow `next_cursor`) |
| `jobs.cancel feature=squad` | Cancel every running squad run | `--raw GET /v1/squad/tasks`, then `--raw GET '/v1/squad/tasks/<id>/runs?status=running'` per task, then `--raw POST /v1/squad/runs/<run>/cancel` |
| `grants.delete all` | Delete every remembered grant | `--raw GET /v1/grants`, then `--raw DELETE /v1/grants/<id>` for each item |

`steps.approve` and `overview.open` appear in `--list` as reserved names for a later release. They are not available yet: running either reports an unknown action.

**Raw requests.** `--raw` sends the method and the full `/v1/…` path as given. The body comes from `--data` as literal JSON, `@file`, or `-` for stdin.

```sh
awman daemon api status --json
awman daemon api grants.list
awman daemon api grants.delete id=grant_0123456789abcdef0123456789abcdef
awman daemon api jobs.cancel id=cmd_e5f6a7b8e5f6a7b8e5f6a7b8e5f6a7b8
awman daemon api --raw GET '/v1/worker/commands?status=running&limit=10' --json
awman daemon api --raw PATCH /v1/squad/tasks/task_0123456789abcdef0123456789abcdef --data '{"paused": true}'
awman --remote build daemon api sessions.list status=active
```

### Agent commands

Commands submitted through `POST /v1/worker/commands` expose an agent snapshot and
management operations across the configured runtime, independent of the selected
session's working directory:

| Subcommand | API availability |
|------------|------------------|
| `agents status` | Returns a one-time status snapshot. `--watch` is not available through the API. |
| `agents list` | Lists agents. |
| `agents detail <id>` | Returns details for the selected agent. |
| `agents kill <id>` | Stops and removes the agent; include `--yes` because API requests cannot answer an interactive confirmation. |

For example, set `subcommand` to `agents status` or `agents kill` and pass
arguments such as the agent ID and `--yes` in the request's `args` array. The
result is the same JSON payload as the CLI's `--json` output, emitted as
one `stdout_line` event and stored in the command's `result.data`. The same
commands are documented in [Monitoring running agents](03-agent-sessions.md#monitoring-running-agents).

---

### Sessions

#### Create a session

There are two types of sessions:

**Local session** — bound to a working directory on the server's filesystem:

```sh
curl -sk -X POST https://localhost:9876/v1/worker/sessions \
  -H 'Authorization: Bearer <api-key>' \
  -H 'Content-Type: application/json' \
  -d '{"session_type":"local","workdir":"/home/user/my-project"}'
```

**Remote session** — clones a git repository on the server and operates within the clone:

```sh
curl -sk -X POST https://localhost:9876/v1/worker/sessions \
  -H 'Authorization: Bearer <api-key>' \
  -H 'Content-Type: application/json' \
  -d '{"session_type":"remote","repo_url":"https://github.com/org/repo","branch":"main"}'
```

`session_type` defaults to `local`. The API body uses `session_type` as its discriminator (`local` or `remote`); the `awman remote session start` CLI exposes the same choice as `--type`. Both types return HTTP 201 immediately with the new session's record, whose `id` names it in every later request (shortened here):

```json
{
  "id": "ses_a1b2c3d4e5f67890abcdef1234567890",
  "status": "active",
  "setup_status": "initializing",
  "session_type": "local",
  "workdir": "/home/user/my-project",
  "created_at": "2026-11-06T10:00:00.000Z"
}
```

Setup (cloning, for a remote session, then the same checks and image preparation as `awman ready`) continues in the background. Commands can be submitted once `GET /v1/worker/sessions/:id` reports `ready`; until then `POST /v1/worker/commands` returns HTTP 409 `session_not_ready`. [`POST /v1/worker/runs`](#one-shot-runs) queues a command without waiting.

**Remote session options** — a remote session body can also carry these optional fields, all of which require `branch`:

```json
{
  "session_type": "remote",
  "repo_url": "https://github.com/org/repo",
  "branch": "feature/login-fix",
  "base_ref": "release/2.4",
  "merge_refs": ["feature/shared-types", "feature/api-client"],
  "push": true
}
```

| Field | Meaning |
|-------|---------|
| `branch` | The session branch. If it exists on `origin`, the session continues it; otherwise it is created. |
| `base_ref` | Branch, tag or commit the new session branch is created from. Defaults to `origin`'s default branch. If `branch` already exists on `origin`, setup fails (omit `base_ref` to continue it). |
| `merge_refs` | Branch names on `origin`, merged into the session branch in order before the session becomes `ready`. |
| `lease` | Creates the session with an [owner lease](#session-leases). For the local owner only, and for both session types. |
| `snapshots` | Lets the local owner take [workspace snapshots](#workspace-snapshots) of the session, or start it from one. Does not require `branch`. |
| `push` | When `true`, the session branch is committed and pushed to `origin` after each successful `exec` workflow or prompt command. Default `false`. |

<a id="session-agents"></a>
**Agents** — setup prepares the image of the default agent (`agents.default`). If the session's commands use other agents, name them in `agents`, so that their images are ready before the first command:

```json
{ "session_type": "local", "workdir": "/home/user/my-project", "agents": ["codex", "opencode"] }
```

Setup then prepares exactly these agents, and does not look at the default agent's image. `agents` has no capability name: a daemon that predates it ignores the field and prepares the default agent's image. If the image of any of them can't be prepared, setup fails. The field works for both session types and in the `session` part of [`POST /v1/worker/runs`](#one-shot-runs), and the session's record shows it as it was sent. It doesn't choose the agent of a command: use `--agent` for that.

| Request | Answer |
|---------|--------|
| An empty list, a malformed name, or a name listed twice | HTTP 400 `session_agents_invalid` |
| An agent that has no definition | HTTP 400 `session_agent_unknown`; nothing is cloned |
| A custom agent whose definition is not approved, in a local session | HTTP 403 `agent_untrusted` |
| A remote session with a name that this server doesn't know | Accepted, because the repository can define the agent. If the clone has no such definition, or it is not approved, setup fails with `setup_error.stage` `resolve_agent` |

**Repo context key** — a session body of either type can carry an optional `context_key`, such as `"context_key": "team-notes"`. The session's repo context then lives in the [keyed directory](#context-api) for that key instead of the one inferred from the repository's `origin`, so sessions on different clones or remotes can share notes. The key must match `^[a-z0-9][a-z0-9._-]{0,127}$`; an invalid key returns HTTP 400 `invalid_argument_value` and creates no session. The key is echoed in the session's create and detail responses and survives a daemon restart. A `context_key` selects the directory only: the agent sees it when the command's overlays include `context(repo)` (see [Keyed repo context](08-overlays.md#keyed-repo-context)).

For a remote session, the optional `git_auth` object supplies credentials for
clone, setup fetch, remote-ref lookup and host-side push-back:

```json
{
  "git_auth": { "kind": "token", "token": "<token>" }
}
```

`kind` is `token` or `basic`. A token may include an optional `username`
(default `x-access-token`); `basic` requires `username` and `password`. The
secret is non-empty and at most 8 KiB; a username is non-empty and at most 256
bytes. Values cannot contain CR, LF or NUL. Do not put credentials in
`repo_url`: URL user information, query strings and fragments are rejected.
Credentials are held in daemon memory only. A daemon restart loses them; a
later operation on that session fails with `credentials_lost`, so create a new
session and resubmit the credential. Session credentials are supported only
for HTTPS repositories and loopback HTTP repositories, and only on platforms
where `/v1/status` advertises `session_git_auth`. Other URLs are refused with
`git_auth_unsupported_url`; unsupported platforms return
`git_auth_unsupported_platform`. Invalid shapes return `invalid_git_auth`.
An authentication failure during the synchronous merge-ref lookup returns
HTTP 422 `git_auth_failed`; during asynchronous setup or a command it appears
as `failure.stage: "git_auth"`, `failure.code: "git_auth_failed"`. If a
credentialed session is used after its in-memory credential has been lost,
admission fails fast with `credentials_lost` (HTTP 409) where possible; setup
or a queued command interrupted by restart reports the same structured failure.

`base_ref`, `merge_refs` and `push` are only valid on remote sessions (a local session returns HTTP 400 `session_field_remote_only`), and each requires `branch` (HTTP 400 otherwise). A `branch` or `merge_refs` entry that is not a valid git branch name, or a malformed `base_ref`, is also rejected with HTTP 400. Merge targets reject `HEAD`, hexadecimal commit spellings (including abbreviated SHAs), and names advertised only as tags. A name that exists as both a branch and a tag selects the branch. An entirely missing ref fails during setup.

**Setup stages.** `GET /v1/worker/sessions/:id` reports the stage the session is in: `initializing`, `cloning_repository`, `setting_up_branch`, `merging_refs`, `running_ready`, then `ready` (or `failed`). The `merging_refs` stage runs only when `merge_refs` is non-empty; each ref is merged as `origin/<ref>` in order, and progress is reported per ref. If a ref does not exist on `origin`, or a merge conflicts, setup fails, the error names the stage (for a conflict it lists the conflicting paths, or has Git's message if the conflict has no such path), and the clone is deleted. Merge commits use your git identity (`user.name` / `user.email`) when configured, and a built-in awman identity otherwise. Merging needs Git 2.38 or newer on the server; with an older version, setup fails and the error names the version found.

**Pushing results.** With `push: true`, after an `exec prompt` or `exec workflow` command (including dynamic workflows) exits successfully, awman commits any leftover changes and pushes `HEAD` to `refs/heads/<branch>` on `origin`, setting an upstream and never forcing. Staging follows the repository's Git ignore rules. Workflow state JSON and saved dynamic TOML files can enter the commit when they are tracked or are not ignored. Other repository files, including Dockerfiles generated during setup, are eligible leftovers. A fresh branch with no new work is not published; setup merge commits are published even if the command makes no edits. If `origin` already has the same commit, no second push is needed. A successful publication, including a workflow's own push during this command, is recorded as `pushed: {"remote": "origin", "branch": "...", "sha": "..."}`; a no-op reports `pushed: null`. Failed, aborted, paused or cancelled commands are not automatically pushed. For a daemon restart between the end of the agent and the push, see [Pushing after a restart](#pushing-after-a-restart).

Commands share the clone's working state. Edits left by a failed command remain available for repair and are included if a later successful command leaves them in the clone. Workflow teardown runs before the automatic leftover commit: use `commit_changes` then `push_branch` before `create_pull_request` when the PR must already include those edits. A later automatic push updates the same branch.

awman does not look inside submodules or other Git repositories in the clone. A submodule is recorded at the commit that is checked out in it, even if nothing else changed. Uncommitted work inside it is not included, and awman does not push the submodule's own commits: push them from inside the submodule, or others can't fetch them. If awman can't read the submodule's commit ([which layouts it reads](04-security-and-isolation.md#submodules-and-nested-repositories)), the submodule keeps the commit already recorded for it, and the warning gives the reason. A repository that the clone does not know as a submodule is left out. In all these cases the files stay in the workspace, and the command log has a warning that names the path.

Recording the leftover commit in the session clone follows Git's locking. If the clone holds an `index.lock` (or `HEAD.lock`), for example one left by an interrupted Git command, or its index changed while awman was preparing the commit, the push fails with `push_failed` and the clone's index and branch are left as they were. The error names the file. Run the command again once nothing else is writing to the clone; awman does not remove another process's lock.

Push-back retries temporary failures where Git received no response from the
remote. Authentication failures and remote rejections (such as a protected
branch, hook refusal or non-fast-forward update) are not retried. A response
from the remote, even an error response, ends the attempt. Before retrying,
awman checks whether `origin` already points at the commit being published; if
so, it treats publication as successful without pushing again. Cancellation
during a retry wait ends with `cancelled`. The retries are bounded and do not
force-push.

The structured `result.failure` distinguishes these outcomes:

| `stage` | `code` | Meaning |
|---------|--------|---------|
| `git_auth` | `git_auth_failed` | Git credentials were refused or unavailable during a Git operation. |
| `push` | `push_unreachable` | Push-back could not get a remote response before retrying was exhausted. |
| `push` | `push_failed` | The remote rejected the push or another non-retryable push error occurred. |
| current operation | `cancelled` | The command was cancelled, including during retry wait. |
| `git_auth` | `credentials_lost` | The session had `git_auth`, but a daemon restart cleared its in-memory credential. |

A command with one of these push failures ends with `status: "error"`, even if
its agent succeeded.

Each scheduled retry also emits a `push_retry` event with `attempt`,
`max_attempts`, `operation` (`push` or `ls-remote`), `delay_ms` and a safe
`remote` identifier. It contains no Git output or credentials. Clients can
detect these result codes and events through the `push_retry_codes` and
`push_retry_events` capabilities; `git_auth_failure` identifies support for
the structured Git authentication failure code.

After a failure, local commits remain in an open session's clone. A run with
`close_on_finish: true` closes the session and deletes its clone after retries
and final result recording, including on failure. Leave `close_on_finish` false
when you need to recover unpublished commits. Correct remote branch policy
and submit another successful command to publish the remaining changes. If
session credentials have expired or were lost, preserve the commits before
opening a new credentialed session. If the command was cancelled or the connection was lost,
inspect the remote branch first: a push may have landed before awman observed
the interruption. An already-published matching commit is recognized on the
next push attempt.

The push runs on the host as the user running the daemon. Without `git_auth`,
Git uses that user's global configuration and credentials, including SSH keys
and global credential helpers. With `git_auth`, awman uses the supplied
credential without falling back to global authentication files. Make sure the
selected credential can access `repo_url`. Host push-back uses isolated Git
metadata with hooks and repository-configured helpers disabled; the
destination comes from the session's saved URL. System Git configuration is
not read.

**Local sessions** bind to an existing directory on the server. The directory must be in the allowlist (a `daemon.features.worker.push.workDirs.allow` entry, or a Git repository directly beneath a `daemon.features.worker.push.workDirs.roots` root). Commands run against that directory; an `exec workflow` with `--worktree` (implied by the API's default `--yolo`) runs in a worktree of it under `~/.awman/worktrees/`.

**Remote sessions** clone a git repository into `<API root>/sessions/<session_id>/<repository-folder>` on the server. The API root is `api/` under the awman home (`$AWMAN_HOME`, else `$XDG_DATA_HOME/awman`, else `~/.awman`). Commands run inside the clone. Closing the session deletes the clone; command logs remain in API storage. This is useful for running ephemeral CI jobs without a local checkout.

#### End-to-end example: remote session with setup and teardown

The server clones the repository when the session is created; the workflow's setup installs dependencies, its steps implement the feature, and teardown tests, commits, pushes and opens a pull request.

**1. Create a remote session and wait for `ready`:**

```sh
SESSION=$(curl -sk -X POST https://localhost:9876/v1/worker/sessions \
  -H 'Authorization: Bearer <api-key>' \
  -H 'Content-Type: application/json' \
  -d '{"session_type":"remote","repo_url":"https://github.com/org/my-project","branch":"main"}' \
  | jq -r .id)

until [ "$(curl -sk https://localhost:9876/v1/worker/sessions/$SESSION \
  -H 'Authorization: Bearer <api-key>' | jq -r .setup_status)" = ready ]; do sleep 5; done
```

**2. The workflow file, committed in the repository as `aspec/workflows/implement-feature.toml`:**

```toml
name = "implement-feature"
teardown_on_failure = true

[[setup]]
type = "run_shell"
command = "npm install"

[[steps]]
name = "implement"
prompt = """
Analyze the following work item and implement the feature:

{{work_item_content}}
"""

[[steps]]
name = "review"
depends_on = ["implement"]
prompt = "Review the implementation for correctness and style."

[[teardown]]
type = "run_shell"
command = "npm test"

[[teardown]]
type = "commit_changes"
message = "feat: implementation from automated workflow"

[[teardown]]
type = "push_branch"

[[teardown]]
type = "create_pull_request"
title = "feat: auto-implemented feature"
base = "main"
```

API commands default to `--yolo`, which implies `--worktree`, so the run already happens on its own branch; `push_branch` with no fields pushes that branch.

**3. Submit and follow it:**

```sh
CMD=$(curl -sk -X POST https://localhost:9876/v1/worker/commands \
  -H 'Authorization: Bearer <api-key>' \
  -H 'Content-Type: application/json' \
  -d '{"session_id":"'"$SESSION"'","subcommand":"exec workflow","args":["aspec/workflows/implement-feature.toml","--work-item","0053"]}' \
  | jq -r .command_id)

curl -Nsk https://localhost:9876/v1/worker/commands/$CMD/events -H 'Authorization: Bearer <api-key>'
```

Notes:

- Setup and teardown steps run in containers with the session's checkout mounted, like agent steps. Because `teardown_on_failure = true`, teardown runs even if a step fails.
- If the workflow is resumed, the whole setup phase runs again, so setup steps should be idempotent.
- `commit_changes`, `push_branch` and `create_pull_request` need a git identity, push credentials and a GitHub token, and `gh` in the base image. A headless run with an unresolved prerequisite fails before launch by default, so grant them in `args` (for example `"--prerequisite-token","env:GITHUB_TOKEN"`); see [Workflow prerequisite checks](05-workflows.md#workflow-prerequisite-checks).
- When the command finishes, `result.pull_request.url` names the pull request it opened.
- Closing the session deletes the clone; command records and logs are kept.

Session-creation error responses:

| Situation | HTTP status |
|-----------|-------------|
| `workdir` not in allowlist (local) | 403 — names the failed rule and includes the allowed workdirs and roots |
| Invalid `session_type` field | 400 |
| Missing required fields | 400 |
| `base_ref`, `merge_refs` or `push` on a local session, or without `branch` | 400 |
| Invalid branch or ref name | 400 |
| Network error cloning repo (remote) | Create returns 202; asynchronous setup reports `failed` on the session status endpoint |

#### List sessions

```sh
# All sessions (active and closed)
curl -sk https://localhost:9876/v1/worker/sessions \
  -H 'Authorization: Bearer <api-key>'

# Active sessions only
curl -sk "https://localhost:9876/v1/worker/sessions?status=active" \
  -H 'Authorization: Bearer <api-key>'
```

The optional `status` query parameter filters by session status. Accepted values: `active`, `closing`, `closed`. The repeatable `label` parameter filters by [label](#labels) (`label=k=v` or `label=k`; all must match). The optional `setup_status` parameter filters by setup stage (`initializing`, `cloning_repository`, `setting_up_branch`, `merging_refs`, `running_ready`, `ready` or `failed`) and combines with `status` and `label`; for example `setup_status=failed` finds remote sessions whose clone or merge failed. An invalid value returns HTTP 400 `invalid_request`. Without filters, all sessions are returned a page at a time (see [List responses](#api-conventions)).

Every session record carries `setup_status`. When it is `failed`, the record also carries `setup_error: {"stage": "...", "message": "..."}` (omitted if no error was recorded).

The same readiness fields appear on `GET /v1/worker/sessions/:id` and all JSON responses of `DELETE /v1/worker/sessions/:id`. DELETE returns the session record when closed; while draining it returns a closing acknowledgement (202 initially, 200 if already closing) with `session_id`, `status`, readiness, `running_command_id`, `cancelled_count` and `message`.

```json
{
  "items": [
    {
      "id": "ses_a1b2c3d4…",
      "workdir": "/home/user/my-project",
      "status": "active",
      "created_at": "2026-04-20T12:00:00Z",
      "closed_at": null,
      "labels": { "ci/run": "4812" },
      "setup_status": "ready"
    },
    {
      "id": "ses_b2c3d4e5…",
      "workdir": "/home/user/my-project",
      "status": "closed",
      "created_at": "2026-04-19T09:00:00Z",
      "closed_at": "2026-04-19T09:47:13Z",
      "labels": {},
      "setup_status": "ready"
    }
  ],
  "next_cursor": null
}
```

#### Get session detail

```sh
curl -sk https://localhost:9876/v1/worker/sessions/<session-id> \
  -H 'Authorization: Bearer <api-key>'
```

Returns the session record, including its `labels`. It also includes `setup_status` (and `setup_error` when setup failed), so a client can tell whether the session is ready for commands without a separate status request. For remote sessions this includes `repo_url`, `branch`, `base_ref`, `merge_refs` (omitted when empty) and `push`. Returns HTTP 404 if the ID does not exist.

#### Close a session

```sh
curl -sk -X DELETE https://localhost:9876/v1/worker/sessions/<session-id> \
  -H 'Authorization: Bearer <api-key>'
```

Gracefully closes a session. All queued commands are cancelled immediately, but any currently running command is allowed to finish before the session is marked closed.

**Behavior:**
- **No queued commands:** Session transitions immediately to `closed` status. Returns HTTP 200.
- **Queued commands, no running command:** All queued commands are cancelled. Session transitions immediately to `closed` status. Returns HTTP 200.
- **Running command:** The session transitions to `closing` status, rejecting new submissions. The running command is allowed to finish. Returns HTTP 202 with details:
  ```json
  {
    "session_id": "ses_a1b2c3d4…",
    "status": "closing",
    "running_command_id": "cmd_456…",
    "cancelled_count": 3,
    "message": "Session is closing. Waiting for running command to complete. Poll GET /v1/worker/sessions/{id} to monitor."
  }
  ```
  Poll `GET /v1/worker/sessions/{id}` to observe the transition to `closed`.

Closed sessions cannot receive new commands. Closing preserves all command records and output files; see [Session cleanup](#session-cleanup) for when they can be removed later. Returns HTTP 404 if the session does not exist.

---

### Session leases

An external runner that uses awman can die, or lose its connection to whatever
gives it work, while its agents go on. With a lease, a session belongs to one
owner for a short time that the owner keeps extending. If it stops doing so,
awman kills the session's work, and only the next owner can use the session.
Two owners never have containers in one session at the same time.

```sh
awman daemon api --raw PUT /v1/worker/sessions/<session-id>/lease --json \
  --data '{"owner": "runner-7", "epoch": 12, "ttl_ms": 30000}'
```

| Field | Meaning |
|-------|---------|
| `owner` | 1 to 200 characters, none of them a control character. A name of your choice for whoever holds the lease. |
| `epoch` | A whole number from 0 to 9007199254740991. Every new owner needs a higher one than the last. |
| `ttl_ms` | 2000 to 600000. How long the lease lasts from this request on. |

What the request does depends on the lease that the session has:

| The session has | Request | Answer |
|-----------------|---------|--------|
| No lease yet | An epoch that is not lower than any it has seen (from [snapshots](#workspace-snapshots)) | The lease is yours |
| A released lease | A higher epoch | The lease is yours |
| A lease | The same `owner` and `epoch` | Renewed |
| A lease, expired or not | A higher epoch | Taken over: the work of the last owner is stopped |
| Any | A lower epoch, the same one with another `owner`, or one whose lease has ended | HTTP 409 `lease_lost`; nothing changes |

```json
{ "owner": "runner-7", "epoch": 12, "expires_at": "2026-03-01T12:00:30.000Z", "stopping": [] }
```

`stopping` names the commands that this request ended. Renew about every third
of `ttl_ms`. To create a session with a lease, send the same object as `lease`
in `POST /v1/worker/sessions`, or as `session.lease` in `POST /v1/worker/runs`.
Its time then covers the setup too. The session's record shows the last `lease`,
with `state` `expired` or `released` once it is not held any more.

**Using the session.** Whatever changes a leased session has to name the current
epoch:

| Request | Where |
|---------|-------|
| `POST /v1/worker/commands` | `lease_epoch` in the body |
| `POST /v1/worker/runs` | `command.lease_epoch`, the same number as `session.lease.epoch`; otherwise HTTP 400 |
| `DELETE /v1/worker/sessions/{id}` | `?epoch=` |
| `DELETE /v1/worker/sessions/{id}/lease` | `?epoch=` |
| [Snapshots](#workspace-snapshots) | `lease_epoch` in the body, as always |

Without it, the answer is HTTP 409 `lease_required`. With another epoch, or on a
session that has no lease, it is `lease_lost`. Neither answer is kept for an
`Idempotency-Key`, so you can correct the request and send it with the same key.

**When a lease ends** because it expired, was taken over or was released, awman
does the same each time:

- Queued commands are cancelled, and running ones are killed, without the usual
  time to finish. A setup that still runs is stopped, except when a session
  that had no owner gets its first lease. A stopped setup leaves the session
  `failed`. No owner can use it any more, so create a new one.
- They end as `cancelled`, with `failure.code` `lease_expired`, `lease_lost`
  (taken over) or `lease_released`.
- Nothing more of them is pushed, no snapshot that is still `pending` is stored,
  and a workflow's teardown does not run. A push that has already begun may
  still arrive.
- A command that had recorded its result before that keeps it.
- The session stays, with its files. The next owner's commands wait until the
  runtime has confirmed that the last containers are gone. If it can't, new
  commands get [`session_cleanup_pending`](#after-a-daemon-restart), and awman
  keeps trying.

The first lease of a session also ends the commands that were sent without one,
as `lease_lost`. A session that is closing can't be taken over (HTTP 409
`session_closing`), but its owner can still renew the lease while it drains.

**How fast.** The containers of an expired lease are gone within two seconds
of `expires_at` if the runtime answers. If Docker itself hangs, nobody can
promise when a container is gone. The session is then held back until Docker
says so.

**Across a restart.** Leases continue with the time that they had left. If one
ran out while awman was not running, it ends when awman starts, before any
command does. With Docker and Apple Containers, containers go on while awman is
down, so they can outlive the lease by the time until awman runs again. A
builtin VM ends together with the daemon.

**Who can do this.** Only the local owner, through the owner-only socket or named
pipe. An API key on a network listener gets HTTP 403 `forbidden` for the lease
routes and for `lease`, `lease_epoch` and `?epoch=`. It can read a leased session
and its commands, but not send, cancel or close anything in it. The local owner
can cancel a single command without the epoch. A request that a web page or a
proxy passed on, with an `Origin`, `Forwarded` or `X-Forwarded-For` header, gets
the same answer as one from the network.

### Workspace snapshots

A workspace snapshot is the state of a session's files at one moment, stored
away from the machine and named by an ID such as `git-refs.1.…`. Keep the ID as
an opaque string. Snapshots belong to a `key`, a name you choose for one line
of work, and to a `lease_epoch`, a number that only goes up as the work passes
from one owner to the next.

Snapshots are for the local owner only, through the owner-only socket or named
pipe. An API key on a network listener gets HTTP 403 `forbidden`.

The global setting `daemon.features.worker.snapshotMethod` says how new
snapshots are stored. The only method is `git-refs`: each snapshot is a commit
in the session's own repository, under a hidden ref named
`refs/awman/snapshots/<SHA-256 of the key>/<epoch>-<number>-<commit>`. A normal
clone or fetch does not get these refs, and they are neither branches nor tags.

**Hidden is not private.** Anyone who can read the repository can fetch these
refs, with every file in them, including untracked files that Git does not
ignore.

#### Create a session with snapshots

Snapshots need a [remote session](#create-a-session) that was created with
`snapshots`:

```sh
awman daemon api --raw POST /v1/worker/sessions --json \
  --data '{"session_type": "remote", "repo_url": "https://github.com/org/repo.git", "branch": "work/42", "push": true, "snapshots": {"key": "thread-42", "from": "git-refs.1.…"}}'
```

| Field | Meaning |
|-------|---------|
| `key` | Required, 1 to 200 characters. The line of work that the snapshots belong to. Use one key for one line of work in a repository, also when it moves to another machine. |
| `from` | Optional. Start from this snapshot instead of the branch alone. Not together with `base_ref` or `merge_refs`. |

A session that starts from a snapshot has the same files as the one that took
it, before any agent runs. `HEAD` is the commit that the agent was on, and what
was not committed is there as uncommitted changes. What was staged is a change
too, but no longer staged. If `from` cannot be used, setup fails with
`snapshot_not_found` in `setup_error` and never starts from something else.
`from` can belong to another key. That snapshot is then only read, and the new
session has a line of work of its own.

If the session's branch has moved on since the snapshot, it matters who pushed:

- **awman pushed later work of the same key.** The session starts from that work
  and merges nothing, because the push already has what was changed or deleted
  since the snapshot. This also holds if the later command had nothing to push,
  or if the branch is not on the remote.
- **Only somebody else pushed.** The session starts on the newest commit of the
  branch, with the snapshot's changes on top, not committed. If they are in
  conflict, or the daemon's Git is older than 2.38, the session starts with
  exactly the snapshot, and the daemon's log says why.

#### Take a snapshot

```sh
awman daemon api --raw POST /v1/worker/sessions/<session-id>/snapshots --json \
  --data '{"lease_epoch": 12, "stored": "git-refs.1.…"}'
```

| Field | Meaning |
|-------|---------|
| `lease_epoch` | Required, a whole number from 0 to 9007199254740991. The caller's epoch for the key. A session refuses one that is lower than any it has seen, and one with a [lease](#session-leases) refuses all but the lease's. |
| `wait` | `true` (the default) answers when the state is final. `false` answers as soon as the files are saved on this machine. |
| `stored` | Optional. The newest snapshot of this key that you have safely noted. awman removes the older ones in the background. |
| `git_auth` | Optional credentials for this request only, in the [same form as for a session](#create-a-session). Needed after a daemon restart if the session was created with `git_auth`. |

The answer is HTTP 200 with a final state, or 202 while it is `pending`:

```json
{ "id": "git-refs.1.…", "state": "stored", "changed": true, "failure": null }
```

| `state` | Meaning |
|---------|---------|
| `pending` | The files are saved on this machine only. **Do not rely on the ID yet:** it is lost if the machine or the daemon stops. |
| `stored` | The snapshot is in the repository, and its ID works on any machine. |
| `failed` | Final. The ID is of no use, and `failure` has a `code` and a `message`. |

`changed` is `false` if neither the files nor the agent's commit changed since
the last snapshot. The answer then has that one's ID and its state now. After
awman has pushed the work of a command, the next snapshot is always a new one.

Ask for the state of one that was `pending`, for at most `wait_ms` milliseconds
(0 to 30000, default 0):

```sh
awman daemon api --raw GET '/v1/worker/sessions/<session-id>/snapshots/<id>?wait_ms=10000'
```

It answers with the same object, without `changed`. `failure.code` is one of:

| `failure.code` | Meaning |
|----------------|---------|
| `push_failed` | The remote refused the snapshot |
| `push_unreachable` | The remote was not reached, also after the retries |
| `git_auth_failed` | The Git credentials were refused |
| `lease_lost` | A higher `lease_epoch` came, or the session's lease ended, before it was stored |
| `session_closed` | The session was closed before it was stored |
| `daemon_restarted` | The daemon stopped before it was stored |

After a failure, take another snapshot. It gets an ID of its own, also if
nothing changed.

What a snapshot holds:

- Every tracked and untracked file that Git does not ignore. Ignored files are
  left out, and so are files that awman itself placed in the clone.
- You can take one while a command runs. It changes nothing that the agent can
  see: not `HEAD`, not the index, not the branch. A process that is writing at
  that moment can be caught halfway through a file.
- Of a submodule, only its commit. If that commit was never pushed to the
  submodule's own repository, the snapshot is taken all the same, but another
  machine cannot fetch the submodule.
- Each snapshot is pushed with all the uncommitted work of that moment, not
  only what changed since the snapshot before. After a new 50 MB file, a
  snapshot of one small further change sends those 50 MB again. Commit and
  push large files to keep snapshots small.
- If it would leave out anything else, it is refused with
  `snapshot_incomplete`, and `details` has the `path` and the `reason`:
  `sparse_checkout`, `submodule_changes` or `nested_repository`. A submodule
  that is too large to check counts as `submodule_changes`.

Each session takes one snapshot at a time and stores them in order. Storing one
is a push to the repository. If `stored` names a newer snapshot than before, the
clean-up is a second push, when there is anything to remove. So a caller that
sends `stored` each time makes two pushes for each snapshot. GitHub recommends
at most 6 pushes a minute for one repository, which is about three such
snapshots a minute for all sessions together, and it refuses files over 100 MB.
Closing a session removes no stored snapshot.

A snapshot fails if the clone has more than 10 GiB of Git objects.

With `push: true`, awman also creates such a ref for the commit that it pushes
after a command, so that it knows its own work later. The ref goes in the same
push as the branch, and removing the one before it is a push of its own. If
there is nothing to push but the ref, awman tries that once. A failure is only
logged, and the command succeeds all the same. awman keeps the last one of the
key and removes it together with the snapshots; `removed` counts it too.

| `code` | HTTP status | Meaning |
|--------|-------------|---------|
| `snapshot_invalid` | 400 | An ID that awman cannot read, a `stored` of another key or with the highest number an ID can have, or a `key` or `lease_epoch` out of range |
| `snapshot_not_found` | 404 | The session does not know the ID, or awman has removed the snapshot |
| `snapshots_not_enabled` | 409 | The session was created without `snapshots` |
| `lease_lost` | 409 | `lease_epoch` is lower than one that the session has seen, or than the one in a `from` with the same key, or is not that of the session's live [lease](#session-leases) |
| `snapshot_incomplete` | 409 | The snapshot would leave out files, see above. Nothing is taken |
| `snapshot_empty_repository` | 409 | The repository has no commit yet |
| `snapshot_workspace_changed` | 409 | Files changed while awman read them, twice in a row. Try again |
| `snapshot_pending` | 409 | `stored` names a snapshot that is `pending` or `failed`. Nothing is taken or removed |
| `snapshot_method_unavailable` | 409 | This awman does not have the method that made the ID |
| `credentials_lost` | 409 | The session's Git credentials were lost in a restart. Send `git_auth` |
| `feature_disabled` | 503 | Worker push is disabled, or the worker is draining |
| `feature_degraded` | 503 | The worker is recovering from a crash. Try again later |

#### Release snapshots

awman never removes a snapshot because of its age. Release the ones you no
longer need, from any machine and without a session:

```sh
awman daemon api --raw POST /v1/worker/snapshots/release --json \
  --data '{"repo_url": "https://github.com/org/repo.git", "key": "thread-42", "lease_epoch": 12, "keep": "git-refs.1.…"}'
```

| Field | Meaning |
|-------|---------|
| `repo_url` | The repository that holds the snapshots, with the same rules as for a [remote session](#create-a-session). |
| `key` | The line of work whose snapshots to remove, 1 to 200 characters. |
| `lease_epoch` | A whole number from 0 to 9007199254740991. Snapshots with a higher epoch are never removed. Send the highest number if no owner comes after this and you do not know the last epoch. awman does not store it, so the key can be used again with any epoch. |
| `keep` | Remove only snapshots older than this one. `null` removes all of the key's snapshots up to `lease_epoch`. The field is required. |
| `git_auth` | Optional credentials for this request only, in the [same form as for a session](#create-a-session). They are never stored. Without them, awman uses the Git credentials of the user running the daemon. |

The answer is HTTP 200 with two counts:

```json
{ "removed": 7, "failed": 0 }
```

`removed` counts the snapshots that are gone, also if another request removed
them at the same time. `failed` counts the ones that are still there, for
example because the remote refused to delete them. The next call tries them
again, so repeating a request is safe. If the remote refuses the whole request
and nothing is gone, the answer is `push_failed` instead.

Do not create refs of your own whose names begin with the full name of a
snapshot's ref, such as `<ref>x`, or branches and tags with that full name. If
awman sees one, it keeps the snapshot and counts it as failed. One such as
`<ref>x` that is created during the clean-up can be deleted with the snapshot.
awman never makes such names itself, and branches and tags are never deleted.

awman deletes at most 150 refs in one push. Some hosts recommend a limit on the
pushes to one repository, such as 6 a minute on GitHub, so release snapshots as
you go instead of collecting thousands of them.

The route follows the same switch as creating a session: while worker push is
disabled or the worker is draining, it is refused with `503 feature_disabled`,
and while the worker is recovering with `503 feature_degraded`. A release takes at most two minutes, and ends early when the
client disconnects or the daemon stops. Some of the snapshots may then already
be gone, so repeat the request.

If the request fails before the remote is changed, nothing is removed:

| `code` | HTTP status | Meaning |
|--------|-------------|---------|
| `snapshot_invalid` | 400 | `keep` is not a snapshot ID or belongs to another key, or `key` or `lease_epoch` is out of range |
| `snapshot_method_unavailable` | 409 | This awman does not have the method that made `keep`; `details.method` names it |
| `snapshot_not_found` | 404 | `keep` is not stored in this repository |
| `snapshot_pending` | 409 | `keep` is `pending` or `failed` in a session of this daemon |
| `worker_busy` | 409 | Four releases are already running; try again later |
| `git_auth_failed` | 422 | The Git credentials were refused or unavailable |
| `push_unreachable` | 502 | The remote could not be reached or did not answer in time. The removal may still have happened if the connection was lost during it, so repeat the request |
| `push_failed` | 502 | The remote refused the whole request, or there is no such repository. Nothing was removed |

When the space comes back is up to the Git server. Many servers keep data that
no ref points to for some time, or for good.

To clean up by hand, for example after an owner that is gone for good, list the
refs and delete the ones you do not need. Push from a new, empty repository, as
shown:

```sh
git ls-remote <url> 'refs/awman/snapshots/*'
git init --bare empty.git
git --git-dir=empty.git push --prune <url> '*:<ref>*'
```

If `git ls-remote` shows object IDs of 64 characters instead of 40, the
repository uses SHA-256. Create the empty one with
`git init --bare --object-format=sha256 empty.git` then.

Use the full name of the ref, and keep the quotes and both `*`. Do not use
`git push --delete <ref>`: if the ref is already gone, Git deletes a branch with
the same name instead.

---

### Commands

Commands are submitted to a session and execute asynchronously. Submit a command and receive a `command_id` immediately; poll the command endpoint to track progress and retrieve output.

#### Submit a command

```sh
curl -sk -X POST https://localhost:9876/v1/worker/commands \
  -H 'Authorization: Bearer <api-key>' \
  -H 'Content-Type: application/json' \
  -d '{"session_id":"<session-id>","subcommand":"exec prompt","args":["hello"]}'
```

Dispatches a subcommand to the session named by the `session_id` field in the JSON body. The `x-awman-session` header is still supported as an alternative; if both are sent they must name the same session, otherwise the request is rejected with HTTP 400 `invalid_request`. Idempotency comparison covers whichever form was sent.

The API accepts `init`, `exec prompt`, `exec workflow`, `agents status|list|detail|kill` (see [Agent commands](#agent-commands)), and the `squad` task and daemon commands except `squad attach` (which needs an interactive PTY) and `squad env`. `chat` is available only as an [owner-local automation terminal](#automation-turns-and-terminals). Other commands — including `ready`, `config`, `new`, `clean` and `remote` — are refused with HTTP 400 `invalid_request` ("command not available via API"), and the response lists the available commands. The [Command Reference](14-command-reference.md) marks each command's frontends.

#### Initialize a project

Use `init` as a setup command before running a dynamic workflow in a repository
that has not yet been initialized for its agent:

```sh
curl -sk -X POST https://localhost:9876/v1/worker/commands \
  -H 'Authorization: Bearer <api-key>' \
  -H 'Content-Type: application/json' \
  -d '{"session_id":"<session-id>","subcommand":"init","args":["--agent","claude"]}'
```

The `--agent <name>` argument selects the agent whose project Dockerfile to
prepare; it defaults to `claude`. `--aspec` is also accepted. API init runs
headlessly with setup defaults: it keeps an existing project Dockerfile and
`aspec/`, skips the agent audit and work-items setup, and creates the default
`Dockerfile.dev` from awman's project template when no project Dockerfile
exists. It never overwrites an existing Dockerfile, including an empty one.
When `runtime.dockerfile` points to a missing path inside the repository, init
creates the template at that configured path, creating missing directories.
If the configured path is outside the repository, init skips it and reports
why.

Poll `GET /v1/worker/commands/{id}` until the command finishes. For a
successful init, `result.data` contains the typed init result and its `files`
array. Paths are relative to the session repository when possible. Each entry
has a `kind`, a `status` and an `uncommitted` flag:

| Field | Values |
|---|---|
| `kind` | `project_dockerfile`, `repo_config` (`.awman/config.json`), `agent_dockerfile` (`.awman/Dockerfile.<agent>`), or `aspec_file` (one entry per template file written by `--aspec`) |
| `status` | `created` or `updated` — init wrote the file; `kept` — init left it byte-for-byte unchanged; `skipped` — init did not create it, with a `reason` |
| `uncommitted` | `true` when the file is new or differs from the repository's last commit, so there is something to commit. Files matched by `.gitignore` are `false`. |

A skipped project Dockerfile entry is included when init cannot create the
configured path. For example, on a fresh repository:

```json
{
  "result": {
    "data": {
      "agent": "claude",
      "aspec_requested": false,
      "summary": {
        "aspec_folder": "Skipped",
        "dockerfile": "Done",
        "config": "Done",
        "audit": "Skipped",
        "image_build": "Skipped",
        "work_items_setup": "Skipped"
      },
      "files": [
        {"path": "Dockerfile.dev", "kind": "project_dockerfile", "status": "kept", "uncommitted": true},
        {"path": ".awman/config.json", "kind": "repo_config", "status": "created", "uncommitted": true},
        {"path": ".awman/Dockerfile.claude", "kind": "agent_dockerfile", "status": "kept", "uncommitted": true}
      ]
    }
  }
}
```

Session setup already prepares a missing project Dockerfile and agent
Dockerfile before the session becomes `ready`, so on a fresh repository init
usually reports them `kept` — they exist, but nothing has committed them yet.
Commit every entry with `"uncommitted": true` (not only the `created` and
`updated` ones) in the session repository, then run the dynamic workflow. For
a local session, commit from the checkout on the server; for a remote session,
commit or push the session clone according to your workflow. The client
controls when these project changes are committed. Running init again after
the commit reports every entry with `"uncommitted": false`.

When a Dockerfile already exists, its entry is reported as `kept`. If the
configured Dockerfile path is outside the repository, the `skipped` entry
includes the path and reason, for example:

```json
{"path":"Dockerfile.dev","kind":"project_dockerfile","status":"kept","uncommitted":false}
{"path":"/opt/shared/Dockerfile","kind":"project_dockerfile","status":"skipped","reason":"runtime.dockerfile /opt/shared/Dockerfile is outside the git root; awman does not create it","uncommitted":false}
```

awman only writes project files inside the repository, and never through a
symbolic link. A configured Dockerfile below a symlinked directory, or at a
path that is a dangling link, a directory or another non-file, is reported
`skipped` with the reason instead of being created or reported `kept`. A
symlinked `.awman/` directory makes init fail before it writes anything.
`--aspec` writes only regular files from the template; links in the template
archive are not created.

Session setup applies the same rules when it prepares a missing project
Dockerfile: it creates missing directories inside the repository, never
overwrites a file, and never creates a Dockerfile outside the repository or
through a symbolic link. If `runtime.dockerfile` names such a path and the
file does not exist, setup fails with that reason in `setup_error`, and
commands — including `init` — are refused with `409 session_not_ready`.
Create the file yourself, or point `runtime.dockerfile` inside the repository,
and open a new session.

For `exec`, put the action in `subcommand` (`exec prompt` or `exec workflow`) and the action's arguments in `args`. A bare `"subcommand": "exec"` with the action as the first `args` entry is rejected at admission with HTTP 400 `invalid_request`:

```sh
# exec prompt via API
curl -sk -X POST https://localhost:9876/v1/worker/commands \
  -H 'Authorization: Bearer <api-key>' \
  -H 'Content-Type: application/json' \
  -d '{"session_id":"<session-id>","subcommand":"exec prompt","args":["Fix the failing tests"]}'

# exec workflow via API
curl -sk -X POST https://localhost:9876/v1/worker/commands \
  -H 'Authorization: Bearer <api-key>' \
  -H 'Content-Type: application/json' \
  -d '{"session_id":"<session-id>","subcommand":"exec workflow","args":["./aspec/workflows/implement-feature.toml","--work-item","0053","--prerequisite-unresolved","warn"]}'
```

Workflow prerequisite options are passed in the same `args` array as CLI
flags: `--prerequisite-identity`, `--prerequisite-ssh`,
`--prerequisite-token`, and `--prerequisite-unresolved`. Use
`--check-prerequisites` to return the prerequisite report without starting the
workflow. API commands run headless by default: flags can grant a specific choice,
but the API caller cannot silently widen the configured credential policy.
Set global `workflows.prerequisites.allowApiClientGrants` to `true` only if API
clients should be allowed to grant credentials beyond the normal policy.

**Workflow files:** For `exec workflow`, the workflow file path is specified as a positional argument relative to the session's working directory (same format as the CLI). The file must exist within the session's working directory and be a valid TOML or YAML workflow definition. Workflow files are never passed as inline JSON — always use file paths.

Invalid prerequisite syntax and unsupported `secret:NAME` return HTTP 400 at admission. Credential-widening requests return HTTP 403 unless globally authorized. Accepted responses include the secret-free resolved policy in `flags_applied.prerequisites`.

Optional body field `interaction` (`"headless"` or `"interactive"`) is the
typed way to choose the mode. When omitted, the server uses
`daemon.features.worker.push.interaction` (default `headless`). For
`exec prompt` and `exec workflow`, `--headless`/`-n` and `--interactive` in
`args` request the same choice; if a body field and flag disagree, admission
returns HTTP 400 `invalid_request`. A request that differs from the configured
mode is refused with HTTP 400 `interaction_override_refused` unless
`daemon.features.worker.push.allowOverride` is `true` (the default). Refused
requests are not enqueued.

Returns immediately with a command ID — the command is **enqueued** and execution is asynchronous:

```json
{
  "command_id": "cmd_e5f6a7b8…",
  "flags_applied": { "yolo": true, "headless": true }
}
```

The optional `secrets` field supplies values for command overlays that request
`env(NAME)`. The request needs both: the overlay in `args` asks for the
variable, and `secrets` gives its value.

```json
{
  "session_id": "<session-id>",
  "subcommand": "exec prompt",
  "args": ["--overlay", "env(DEPLOY_TOKEN)", "hello"],
  "secrets": { "DEPLOY_TOKEN": "<value>" }
}
```

It is also accepted as `command.secrets` by `POST /v1/worker/runs`. A command
may supply up to 32 secrets. Each value must be a non-empty string of at most
8192 bytes without NUL. Names are at most 128 bytes and must match
`^[A-Z_][A-Z0-9_]*$`; duplicate names are rejected. These values override the
host environment for the matching `env(NAME)` overlay. The overlay must
explicitly request each variable; command secrets are not added to every
container environment.

Secret overrides for runtime-control, loader, interpreter, proxy, and terminal variables
(such as `DOCKER_HOST`, `DOCKER_CONFIG`, `PATH`, `LD_PRELOAD`, `HTTPS_PROXY`,
and `TERM`) fail before launch. Name-only environment delivery uses the host
runtime client's environment, so these names remain reserved for the worker.

Secret values exist in daemon memory for the command lifetime and are not
written to the command record or idempotency record. After a daemon restart,
queued commands whose secret values were lost fail before execution with
`failure.stage: "preflight"` and `failure.code: "secrets_lost"`; submit the
command again with its secrets. Events, command results and logs are redacted
for registered secret values of 8 or more characters and common encoded forms.
A shorter secret is not hidden. Redaction is not
content scanning for files: `/awman/output` files and raw terminal bytes are
not redacted and must not be used to store or display secrets.

The optional field `on_restart` (`"rerun"` or `"end"`) says what happens to the
command if awman stops while it runs; see
[After a daemon restart](#after-a-daemon-restart). It is also accepted as
`command.on_restart` by `POST /v1/worker/runs`, and the command's detail
response repeats it. Any other value returns HTTP 400, and so does `"rerun"` for
an [automation run](#automation-turns-and-terminals) or together with `lease_epoch`.

The command begins executing as soon as a worker claims it from the queue. **At most one command per session runs at any given time** — commands within a session are processed sequentially in FIFO order. If a command is already running, subsequent commands are queued and wait their turn (they do not block the API request).

**`flags_applied`** reports the API's flag defaults for the submitted command. It lists only flags the command accepts, so it is `{}` for commands that take none, such as `agents list`. For `chat` and `exec prompt` it also reports `automation`, always present: `"auto"`, `"require_full"`, or `null` when automation was not requested. Replaying an idempotent request returns the same body:

| Flag | Behavior |
|------|----------|
| `headless` | `true` unless the request asks for `"interaction": "interactive"` (see below). API workers have no terminal, so by default `exec prompt` and `exec workflow` run in print/batch mode. You never need to pass `--headless`. |
| `yolo` | `true` by default. It is a default, not an override: a `--yolo` value in `args` is kept, and `--plan` or `--auto` in `args` suppresses it. See [Permission modes](03-agent-sessions.md#permission-modes). |

For `exec workflow`, `flags_applied.prerequisites` also carries the resolved credential policy (see above).

Error responses:

| Situation | HTTP status | `code` |
|-----------|-------------|--------|
| Session not found or closed | 404 | `session_not_found` |
| Session is closing (graceful shutdown) | 409 | `session_closing` |
| Session setup still running or failed | 409 | `session_not_ready` |
| Containers of an earlier command could not be stopped | 409 | `session_cleanup_pending` |
| The session has an [owner lease](#session-leases), and `lease_epoch` is missing | 409 | `lease_required` |
| `lease_epoch` is not that of the session's live lease | 409 | `lease_lost` |
| Unknown subcommand | 400 | `unknown_subcommand` |
| Unknown flag | 400 | `unknown_flag` |
| No session named in the body or the `x-awman-session` header, or the two disagree | 400 | `invalid_request` |

See [Error responses](#error-responses) for the full list of codes.

#### After a daemon restart

A command that was running when awman stopped, for whatever reason, is ended or
queued again when the daemon starts:

| Command | Result |
|---------|--------|
| It had already recorded its end | That result is kept |
| Its cancellation was requested | `cancelled` |
| A run with `--automation` whose agent had not ended | `error`, `failure.code: "execution_lost"` |
| A run with `--automation` whose agent had ended | Ended from the recorded end of the agent, without running it again. In a `push: true` session see [Pushing after a restart](#pushing-after-a-restart) |
| It ran under a lease, for example one of a work server | `cancelled`, `failure.code: "daemon_restarted"` |
| `exec prompt` or `chat` | `error`, `failure.code: "execution_lost"` |
| Any other, such as `exec workflow` | Queued again with the next `attempt`; a workflow continues from its saved steps |

`on_restart` changes the last two rows: `"rerun"` queues the command again,
`"end"` ends it with `execution_lost`. A prompt that runs again starts from the
beginning, on top of what its agent had already changed.

awman also stops the containers that such a command left. Until the runtime has
confirmed that they are gone, nothing else starts in the session, and the
command's detail response has `"cleanup_status": "pending"`. The same applies
to a command that ended in any other way and whose containers could not be
stopped. If stopping them fails, new commands for the session are refused with HTTP 409
`session_cleanup_pending`, a workflow's teardown waits, and awman keeps trying
in the background. Other sessions are not affected, and no restart is needed
once the containers are gone. `cleanups_pending` in `GET /v1/status` counts
these commands.

Only the Docker or Apple Containers endpoint that ran the command can confirm
this. If you started awman with another one, for example with a different
`DOCKER_HOST`, the session stays blocked until awman runs with the first one
again. awman's log names both. If that endpoint no longer exists as it was, for
example because Docker was reset between the crash and the restart, the session
stays blocked; there is no command to release it yet, so create a new session.

A workflow that is queued again continues in the [worktree](#existing-worktrees)
it made itself and from its saved steps; steps that had finished are not run a
second time. That holds whatever `--on-existing-worktree` the command was sent
with, also for `recreate`. A worktree that the command did not make is treated as for any
other command: without `--on-existing-worktree resume` the attempt ends with
`worktree_exists`.

##### Pushing after a restart

This applies to a session created with `push: true`, when awman stopped after the
agent of an `exec prompt --automation` run had ended successfully but before
awman had recorded the outcome of the push. After it starts, the daemon
[pushes the branch](#create-a-session) without running the agent again. Until
then the command stays `running`, its detail response has
`"cleanup_status": "pending"`, nothing else starts in the session, and the
session's clone is kept, also with `close_on_finish`.

| Situation | Result |
|-----------|--------|
| The work is not on `origin` yet | Pushed, then `done` with `pushed: {"remote": "origin", "branch": "...", "sha": "..."}` |
| The command's work had already reached `origin`, also if the branch has newer commits on top of it | `done` with the same `pushed` object; nothing is pushed twice |
| There was nothing to push | `done` with `pushed: null` |
| The session used `git_auth`, which the restart cleared | `error`, stage `git_auth`, code `credentials_lost`. awman makes no Git request and never uses the daemon user's own credentials instead |
| `origin` refuses the credential | `error`, stage `git_auth`, code `git_auth_failed` |
| `origin` does not answer, also after the retries | `error`, stage `push`, code `push_unreachable` |
| `origin` rejects the push, for example because the branch diverged | `error`, stage `push`, code `push_failed`. awman never forces a push |
| The session is closed, its clone is gone or was moved, or awman does not know the state of the branch before the command (for example, an older version started it) | `error`, stage `push`, code `push_failed` |
| The command's containers can't be confirmed gone within about two minutes | `error`, stage `push`, code `push_failed`. The session stays blocked until they are gone |
| It was cancelled, or its session lease ended, before the push finished | `cancelled`. A push that already reached `origin` is not undone |

A command that ends in `error` here has `pushed: null`. If the state of the
branch could not be read before the command ran, the failure has the stage and
code of that attempt. The failure message does not include Git's own output.
Restarting again while the push is in progress is safe: awman checks `origin`
before it pushes.

An older awman version may have recorded the successful end of an `exec prompt`
or `exec workflow` without saying what was pushed. If the daemon applies such a
record in a `push: true` session, the command ends with stage `push`, code
`push_failed`.

This recovery does not finish other runs. An `exec prompt` without
`--automation` ends with `execution_lost`, or is queued again with
`on_restart: "rerun"`; inspect the branch and the session's clone. An
`exec workflow` is queued again and pushes when it succeeds. An
`exec workflow --automation` run whose agent had ended successfully ends with
`execution_lost` in a `push: true` session, without a push.

#### Get command status

```sh
curl -sk https://localhost:9876/v1/worker/commands/<command-id> \
  -H 'Authorization: Bearer <api-key>'
```

Returns the current status and metadata for a command, including its source `listener` and optional `trace_parent`. Worker create routes accept a W3C version 00 `traceparent` header; malformed values are ignored. A traced command stream starts with an id-less `queue_status` event carrying that trace and listener. This event leaves the resumable execution-event cursor unchanged.

```json
{
  "id": "cmd_e5f6a7b8…",
  "session_id": "ses_a1b2c3d4…",
  "subcommand": "exec workflow",
  "args": ["deploy.toml"],
  "status": "queued",
  "queued_at": "2026-04-20T12:00:30Z",
  "queue_position": 2,
  "labels": {}
}
```

| `status` value | Meaning |
|----------------|---------|
| `queued` | Enqueued; waiting for a worker to claim it |
| `running` | Claimed by a worker; container is executing |
| `done` | Completed with exit code 0 |
| `error` | Completed with a non-zero exit code |
| `cancelled` | Cancelled by [`POST /v1/worker/commands/:id/cancel`](#cancel-a-command), or before execution by a session kill. Exit code 130 when it had started |

**`log_path` (deprecated).** Responses to requests from a loopback address (`127.0.0.0/8` or `::1`) also carry `log_path`, the path of the command's output log on the server. It is omitted when the TCP peer is not loopback, and is deprecated: read output through `/v1/worker/commands/{id}/events` and `/v1/worker/commands/{id}/outputs`. The address checked is the immediate TCP peer; forwarding headers are ignored. SSH tunnels and proxies running on the API host connect from loopback, so their clients can also receive this field. This check does not establish that the original client is local.

**Other response fields:** `labels` is always present (empty object when none). `cancel_requested_at` appears once running cancellation has been requested and is retained on terminal reads. Optional fields are omitted when unavailable.

**Queue-related response fields** (present when `status = 'queued'`):

| Field | Description |
|-------|-------------|
| `queued_at` | ISO 8601 timestamp when the command was enqueued |
| `queue_position` | 0-indexed position in the session's queue (0 = next to run). Omitted after leaving the queue |
| `worker_id` | ID of the worker task that claimed this command. Retained after completion |

**Result field** (present when `status = 'done'`, `'error'` or `'cancelled'`):

```json
{
  "exit_code": 0,
  "outcome": "done",
  "git": {
    "dirty": false,
    "changed_files": [],
    "changed_files_truncated": false
  },
  "outputs": { "files": 0, "bytes": 0 }
}
```

`result` is the structured description of how the command ended. Optional
fields are omitted when they do not apply:

| Field | Meaning |
|-------|---------|
| `exit_code` | Process or command exit code, when known |
| `outcome` | `done`, `error`, `aborted`, `paused` or `cancelled`; refines the command row's status |
| `failure` | Why a command did not finish successfully: `{ "stage", "code", "message", "step?" }` |
| `failed_steps` | Failed workflow steps, each with its name, phase, index, last `step_attempt`, and known exit code or error |
| `git` | Checkout summary: branch and base/head SHAs when known, dirty flag, and changed-file details |
| `worktree_path` | Retained worktree path, when applicable |
| `pull_request` | `{ "url": "…" }` for a PR opened by a successful `create_pull_request` teardown step |
| `final_message` | The final agent message for `exec prompt` when the selected agent provides structured output ([aw](03-agent-sessions.md#aw-agent-wasm) returns text only). A `chat` command result omits it; verified answers stay available in the turn records |
| `outputs` | `{ "files", "bytes" }` summary of files under `/awman/output` |
| `data` | JSON data for commands with a JSON result. `agents profile list`, `close` and `delete` return the same JSON here as `--json` prints; a profile `close` that fails makes the command `failed` |
| `error` | Legacy error text; ordinary failures use `failure.message`, while setup and cancellation retain their legacy markers |
| `cancelled_at` | Time an accepted cancellation was recorded |
| `pushed` | For sessions configured with `push: true`: `{ "remote", "branch", "sha" }` of the pushed work, or `null` when no push is recorded, as for a failed command. Omitted for other sessions |

Git details apply to commands that execute in a checkout. They are omitted for
queued cancellations and an existing-worktree preflight refusal. Changed files
include uncommitted and untracked edits, are capped at 500 entries, and set
`changed_files_truncated` when entries are omitted. A submodule is included, and
counts as dirty, when it is at another commit, not for edits inside it. Binary files have null line
counts. If diff collection fails, `changed_files_error` explains why the list
is unavailable while known branch, head and dirty facts remain available.
A step that succeeds on retry is removed from `failed_steps`.

`error_status`, `stage` and `setup_error` are deprecated compatibility fields,
filled exactly as before `failure` existed. Use `failure.code` and
`failure.stage` instead of `error_status` and `stage`; use `failure` for
session setup errors instead of `setup_error`. The legacy `error_status` is a
numeric HTTP-style error status; `stage` is set only for an unresolved workflow
prerequisite (`workflow_prerequisites`), a push failure (`push`) and a
`/v1/worker/runs` setup failure (`setup`), and is absent for every other failure and
for cancellations, whereas `failure.stage` is always present; `setup_error`
holds the `/v1/worker/runs` setup details. The legacy
`error` field remains available as the human-readable message — except for a
`/v1/worker/runs` command whose session setup failed: its `error` is the
literal string `"setup_error"`, not a message. The details are in
`result.setup_error` (`{ "stage", "message" }`, or `null`) and in the structured
`result.failure` (`stage: "setup"`, `code: "setup_failed"`, with the setup
message). Read `failure` rather than matching on `error`. A command row
status is only `queued`, `running`, `done`, `error` or
`cancelled`; `aborted` and `paused` are values of `result.outcome`, not row
statuses.

**Failure codes.** `failure.stage` is one of `setup`, `preflight` (after
admission, before any container started), `workflow_prerequisites`, `step`,
`teardown`, `merge` or `push`. `failure.code` is a stable snake_case code; match
on it rather than on `failure.message`. Codes describing how a run ended:

| `failure.code` | Meaning |
|----------------|---------|
| `step_failed` | A workflow main step or the `exec prompt` agent failed (`failure.step` names the step when one is to blame) |
| `teardown_failed` | The main phase finished but a teardown step failed |
| `command_failed` | A non-execution command (for example `agents status`) exited non-zero |
| `push_failed` | The automatic push of a `push: true` session failed |
| `setup_failed` | `/v1/worker/runs` session setup, or an aborting workflow setup step, failed |
| `cancelled` | The command was cancelled (`outcome: "cancelled"`) |
| `aborted` | The workflow was aborted, for example by a step with `abort_on_failure` (`outcome: "aborted"`) |
| `paused` | The workflow paused and can be resumed (`outcome: "paused"`) |
| `invalid_queue_record` | The stored command could not be decoded, so it never ran |
| `internal` | An unclassified failure inside awman, its runtime or its storage |

Any other failure has one code per error condition. Where the [error-code
table](#error-responses) already names a condition, the same code is used
(`unknown_subcommand`, `unknown_flag`, `forbidden_workdir`, `worktree_exists`,
`merge_conflict`, `merge_target_dirty`, `workflow_prerequisites_unresolved`,
`unknown_agent`, `agent_untrusted`). The rest are named after the condition, for
example `work_item_not_found`, `workflow_file_not_found`,
`spec_template_missing`, `invalid_overlay_spec`, `missing_required_argument`,
`invalid_flag_value`, `agent_not_found`, `agent_ambiguous` or
`not_implemented`. A launch refused before anything starts because the agent
cannot honour the requested permission mode is `agent_mode_unsupported`; a
workflow step that resolves to no agent is `workflow_step_without_agent`, and
two steps that may run at once sharing one settings profile is
`concurrent_settings_profile`. All three are stage `preflight`, exit code 2 and
HTTP 400. A command failure reads the same whether it is refused at admission
(session creation, argument validation or command admission) or reported in a
queued command's result: the same `code` (`missing_required_flag`,
`project_not_found`, `project_needs_approval`, …) and the same HTTP status,
which is also its `error_status`. Malformed input with no more specific code
(bad labels, a misplaced `work_item`) is `invalid_request` (400), and a
failure of awman itself is `internal` (500). A
project failure's status follows its code: `project_not_found` is 404,
`project_binding_unauthorized` and `project_observer_forbidden` are 403, a
conflict with the project's current state (`project_name_conflict`,
`project_dir_conflict`, `project_revision_conflict`, `project_needs_approval`,
`project_in_use`) is 409, and every other project code is 422.

**Malformed `args`:** `POST /v1/worker/commands` and the nested command in `POST /v1/worker/runs` validate flags and positional arguments against the command catalogue before enqueueing. Unknown flags or invalid typed values return HTTP 400 without creating a command, for example:

```json
{
  "error": "unknown flag '--not-a-real-flag' for command `exec prompt`\n  try `awman exec prompt --help`",
  "code": "unknown_flag"
}
```

Execution failures after admission are recorded in the command's `result`; poll `GET /v1/worker/commands/{id}` or follow its log stream.

#### Get a command log snapshot

```sh
curl -sk 'https://localhost:9876/v1/worker/commands/<command-id>/events?format=json' \
  -H 'Authorization: Bearer <api-key>'
```

Returns a snapshot of the captured event log, including the command's current
attempt. For a running command it contains events persisted so far; for a
completed command it contains the retained events from every attempt.

```json
{
  "session_id": "…",
  "command_id": "…",
  "attempt": 1,
  "events": [
    {
      "emitted_at": "…",
      "attempt": 1,
      "sequence": 0,
      "payload": { "type": "stdout_line", "data": "…" }
    }
  ]
}
```

The default form of this endpoint is the live SSE stream described below.

#### Stream command logs (live)

```sh
curl -sk https://localhost:9876/v1/worker/commands/<command-id>/events \
  -H 'Authorization: Bearer <api-key>'
```

Opens a persistent HTTP response using [Server-Sent Events (SSE)](https://developer.mozilla.org/en-US/docs/Web/API/Server-sent_events). The server replays persisted events, then sends new events as they arrive. A terminal `event: done` frame means the command really ended: the command status is `done`, `error`, or `cancelled`. The server sends it only after the terminal status is recorded, then closes the response. It does not send `event: timeout`; a worker wait or a quiet command does not mean the command ended.

**SSE event format:**

```
id: 1:0
event: stdout_line
data: {"emitted_at":"…","attempt":1,"sequence":0,"payload":{"type":"stdout_line","data":"<line of output>"}}

id: 1:1
event: stderr_line
data: {"emitted_at":"…","attempt":1,"sequence":1,"payload":{"type":"stderr_line","data":"<line of output>"}}

id: 1:2
event: done
data: {"emitted_at":"…","attempt":1,"sequence":2,"payload":{"type":"done"}}

```

Each SSE frame is terminated by a blank line. Persisted events carry `id: <attempt>:<sequence>`; sequence numbers start at 0 and increase within each attempt. The JSON payload is typed, and the `event:` name identifies its type. Treat `event: done` as the completion signal. Clients that ignore `id:` and continue reading `event:` and `data:` work as before.

Every event JSON object may also include a `source` envelope field describing
where it came from. For attributed work it contains `phase` (`leader`,
`setup`, `main`, `teardown`, `merge` or `push`), and may contain `step_name`,
`step_index`, `container` and 1-based `step_attempt`. The step index is its
position in the workflow definition; `step_attempt` counts retries of that
step. The envelope's `attempt` separately counts command executions after a
daemon restart. Queue notices and terminal `command_status`/`done` events have
no source. Shell setup and teardown output and leader output may have a phase
without a step name.

**Shell example — stream and print until done:**

```sh
curl -sk https://localhost:9876/v1/worker/commands/<command-id>/events \
  -H 'Authorization: Bearer <api-key>' \
| while IFS= read -r line; do
    case "$line" in
      "event: done") echo "--- done ---"; break ;;
      data:\ *)              echo "${line#data: }" ;;
    esac
  done
```

**Behaviour notes:**

- Agents that report OSC 7501 status produce a `program_status` SSE event with
  the latest `state` and optional `kind`, `progress`, `msg`, and `app`. Events
  are sent when the effective status changes; clearing a report produces no
  status event. The event's `source` identifies its workflow step when
  available. These events are also persisted with the command's event log.
- The informational waiting event uses `attempt: 0` and `sequence: 0`; it is not a persisted event or a resume position.
- Normal completion drains buffered stdout/stderr before the final workflow completion notifications and `done`. If a backend leaves an output pipe open, the server waits up to five seconds, logs a warning, and completes; trailing output may be missing in that exceptional case.
- API stdout/stderr are published as lines. Ordinary text and stderr lines retain at most a 64 KiB prefix; if a line is longer, the excess is skipped through the next newline and the emitted line ends with ` [line truncated]`. Invalid UTF-8 is decoded lossily, and a final nonempty line without a newline is still emitted. Structured stdout frames are accepted up to 8 MiB; an oversized frame produces only a bounded activity hint, not its raw contents.
- If the command has already completed when you connect, the server replays its persisted events and sends `event: done` before closing.
- If the client disconnects mid-stream, the command continues executing unaffected.
- An unknown command ID returns HTTP 404. A queued command with no log yet stays connected while it waits for a worker.
- The `Content-Type` response header is `text/event-stream`.
- While a command waits for a worker, the server sends an id-less `status_message` event saying it is waiting, then an SSE comment (`: waiting for command progress`) every 15 seconds. A quiet live stream also gets an id-less `: keepalive` comment every 15 seconds. Comments do not advance the resume cursor. There is no server-side worker-wait deadline and no `event: timeout`; HTTP client timeouts are separate from command completion. With cURL, use `-N` to display frames as they arrive and `--max-time 0` to disable cURL's overall timeout for long-running commands.
- `attempt` is the 1-based execution number for the command. After a restart, a command whose completion was recorded before the interruption is finalized without being dispatched again. A command interrupted before completion is ended or queued again ([After a daemon restart](#after-a-daemon-restart)); if it is queued again, its next execution has a higher `attempt` number and sequence numbering starts again at 0. Its first persisted event is a `status_message` with phase `queue` and message `re-queued after restart (attempt N)`. A damaged recovery file does not keep the daemon from starting: awman sets it aside, logs it, and ends the command with `execution_lost` instead of risking a duplicate side effect. Only an unusable database stops the start. `events.log` appends every attempt, preserving earlier events.

**Resume a stream:** pass the last persisted event ID as `Last-Event-ID` or as the `after` query parameter. The server replays persisted events strictly after that cursor; for a terminal command it also sends the terminal `done` frame so the client can observe completion. This terminal `done` is sent even when the supplied cursor equals or exceeds its ID, so clients should accept a repeated completion notification. If both resume inputs are provided, `?after=` takes precedence. Since earlier attempts remain in `events.log`, a cursor from an earlier attempt is valid and replay continues after it into later attempts. If the cursor's attempt is not present in the log, is 0, or is newer than the command's current attempt, replay restarts at the beginning of the current attempt with a comment such as `: resuming from the start of attempt 2`. A malformed effective cursor returns HTTP 400. A valid query cursor overrides even a malformed `Last-Event-ID` header.

```sh
# Resume after the last frame previously received, e.g. id: 2:17
curl -Nsk -H 'Authorization: Bearer <api-key>' \
  -H 'Last-Event-ID: 2:17' \
  'https://localhost:9876/v1/worker/commands/<command-id>/events'

# Equivalent query form (takes precedence if the header is also present)
curl -Nsk -H 'Authorization: Bearer <api-key>' \
  'https://localhost:9876/v1/worker/commands/<command-id>/events?after=2:17'
```

`awman remote exec --follow` uses this endpoint internally. The cURL form above is equivalent and is useful in scripts where the awman binary is unavailable on the client.

Add `?step=<step-name>` to the live logs URL or JSON snapshot URL to receive only events attributed
to that workflow step. Command-level completion events (`command_status` and
`done`) are still sent so the filtered stream can finish on its own. For
example:

```sh
curl -Nsk 'https://localhost:9876/v1/worker/commands/<command-id>/events?step=implement' \
  -H 'Authorization: Bearer <api-key>'
```

**Structured events:** each event frame carries a named `event:` type (`stdout_line`,
`stderr_line`, `status_message`, `workflow_prerequisites`, `workflow_step_transition`,
`workflow_phase_transition`, `workflow_parallel_step_launched`,
`workflow_parallel_step_exited`, `workflow_parallel_group_finished`,
`command_status`, `step_activity`, `done`) and a JSON `data:` payload, so a client that wants
structured data instead of log lines can read the `event:` field and parse
accordingly. Add `?format=json` to the same URL to fetch the event-log snapshot
described above. It includes all retained attempts and their historical `done`
records, including a marker written immediately before a crash and re-queue.
Interpret those records by `attempt`; only the SSE `done` notification certifies
that the current command is terminal. Resume inputs do not filter this snapshot.

The worker emits exactly one final `command_status` event after recording the
terminal command row, followed by `done`. Its `result` is the same structured
object returned by the command status endpoint. The event's status can be
`paused` or `aborted` even though the persisted row status is `error`; inspect
`result.outcome` for that distinction. The older `status`, `exit_code` and
`error` event fields remain for compatibility; the event's `error` is exactly
`result.error`, so a push failure no longer has a `push: ` prefix there (its
`result.failure.stage` is `push`).

The stream waits for delayed final log writes. If the log cannot be recovered,
it sends completion from the terminal row without event IDs, preserving the
persisted cursor space for a later reconnect.

Structured-output agents can also produce `step_activity` events ([aw](03-agent-sessions.md#aw-agent-wasm) does not; read its stdout and stderr lines). Their
payload is `{ "type": "StepActivity", "data": { "kind": "message" |
"tool_use" | "tool_result" | "thinking", "summary": "…" } }` — `kind` and
`summary` sit inside `data`, like every other event payload. The summary is a bounded
one-line hint (at most 200 characters), and the event's `source` attributes it
to its step. Activity events supplement ordinary stdout/stderr output.

Final messages and activity summaries currently have the same redaction limits
as log text; do not assume they conceal secrets. Any future log redaction must
also cover those fields. Valid structured frames with unknown content produce
bounded activity hints rather than raw tool payloads; malformed JSON lines pass
through as ordinary output.

The status-carrying events use small typed enums rather than free-form
strings, so a client can match on a fixed set of values:

| Field | Values |
|-------|--------|
| `workflow_step_transition.from_status` / `.to_status` | `pending`, `running`, `succeeded`, `failed`, `cancelled`, `skipped` |
| `workflow_phase_transition.status` | `running`, `succeeded`, `failed`, `paused`, `teardown_failed`, `cancelled` |
| `command_status.status` | `done`, `paused`, `aborted`, `error`, `cancelled` |

`workflow_phase_transition` is emitted for the main workflow and for each
setup or teardown phase step. Its `phase` is `setup`, `main`, or `teardown`,
`step_desc` identifies the phase step, and `status` reports its transition.
Setup and teardown transitions let clients track those phases independently of
the main `workflow_step_transition` events.

`workflow_prerequisites` carries a `WorkflowPrerequisites` report with its
phase (`start` or `before_teardown`) and check results. The start report is
emitted before workflow step events; a second report is emitted before
non-cancelled teardown when awman rechecks granted credentials. If prerequisite
policy requires a missing check to fail, the command ends with HTTP status 409
and error stage `workflow_prerequisites`; the response includes the report so
the client can show what needs attention.

#### Get session queue status

```sh
curl -sk https://localhost:9876/v1/worker/sessions/<session-id>/queue \
  -H 'Authorization: Bearer <api-key>'
```

Returns the current queue state for a session — how many commands are queued, which one is running, and recently completed commands.

```json
{
  "session_id": "ses_a1b2c3d4…",
  "queue_depth": 3,
  "running": {
    "command_id": "cmd_456…",
    "subcommand": "exec workflow",
    "args": ["deploy.toml"],
    "started_at": "2026-04-20T12:05:00Z",
    "worker_id": "worker_789"
  },
  "queued": [
    {
      "command_id": "cmd_457…",
      "subcommand": "exec workflow",
      "args": ["test.toml"],
      "queued_at": "2026-04-20T12:01:00Z",
      "position": 0
    },
    {
      "command_id": "cmd_458…",
      "subcommand": "exec prompt",
      "args": ["review the code"],
      "queued_at": "2026-04-20T12:02:00Z",
      "position": 1
    }
  ],
  "recent_completed": [
    {
      "command_id": "cmd_455…",
      "subcommand": "exec workflow",
      "args": ["setup.toml"],
      "status": "done",
      "exit_code": 0,
      "finished_at": "2026-04-20T12:00:00Z"
    }
  ]
}
```

**Response fields:**

| Field | Description |
|-------|-------------|
| `session_id` | The session ID |
| `queue_depth` | Total number of enqueued (not yet running) commands |
| `running` | The currently executing command, or `null` if none |
| `queued` | Array of enqueued commands, in FIFO order, with 0-indexed position |
| `recent_completed` | Array of the 10 most recent completed commands (status `done`, `error` or `cancelled`), newest first |

The `running`, `queued` and `recent_completed` entries each include a `labels` object.

This endpoint is useful for monitoring queue depth and diagnosing stalls in multi-command workflows.

#### Cancel a command

```sh
curl -sk -X POST https://localhost:9876/v1/worker/commands/<command-id>/cancel \
  -H 'Authorization: Bearer <api-key>'
```

Stops a command that has not finished. No request body or `x-awman-session` header is needed. What happens depends on the command's state:

| Command is… | Response | Effect |
|-------------|----------|--------|
| Queued | `200` with the command's status object | Cancelled immediately; it never starts. |
| Running | `202` | The command is told to stop. Its containers are stopped and removed, then the command finishes as `cancelled`. |
| Already finished (`done`, `error`, `cancelled`) | `200` with the command's status object | Nothing changes; the response shows the final state. |
| Unknown ID | `404` `{"error":"Command '<id>' not found"}` | — |

The `202` response means "stopping", not "stopped":

```json
{
  "command_id": "cmd_e5f6a7b8…",
  "session_id": "ses_a1b2c3d4…",
  "status": "running",
  "cancel_requested_at": "2026-04-20T12:06:00Z",
  "message": "Stopping. Poll GET /v1/worker/commands/{id} until status is cancelled."
}
```

Poll `GET /v1/worker/commands/<command-id>` until `status` is `cancelled`. Repeating the cancel while the command is still stopping returns `202` again and keeps the original `cancel_requested_at`. A command that finishes cleanly before the stop takes effect stays `done`; the cancel does not rewrite a completed result.

A cancelled command has `status: "cancelled"` and `exit_code: 130`, unless its agent had already exited with its own nonzero code, which is kept. Its `result` has `outcome: "cancelled"`, `failure.code: "cancelled"` (with the stage it was cancelled in) and the legacy `error: "cancelled"`. A command cancelled while running also carries `cancelled_at`.

**Cancellation is not a failure.** A workflow's `on_failure` retry and remediation handling is not triggered, and `abort_on_failure` is not applied. For a workflow command that is cancelled partway through:

- Teardown still runs, so **cleanup steps are kept**.
- Teardown **skips the publishing steps**: `push_branch`, `create_pull_request` and `poll_ci`. For a session created with `push: true`, the automatic push of the session branch is skipped too.
- A cancel that arrives during teardown or push-back still ends the command `cancelled`. Publishing steps that have not started are skipped; a push already in progress cannot be undone. A command that finished before the cancellation request keeps its result.

After a daemon restart, a recorded cancellation stays cancelled. The daemon stops surviving agents of the command. Once the runtime confirms that they are gone, it finishes the interrupted teardown, and only then does it start another command in that session or delete a one-shot run's clone. Completed cleanup entries are retained; a cleanup entry interrupted by the crash may run again, so cleanup commands should be idempotent. Setup, main steps and remediation are not relaunched during this recovery.

`exec prompt` (including ACP agents), `exec workflow` and dynamic workflows are all cancellable. Closing a session with `DELETE /v1/worker/sessions/:id` still lets a running command finish; use the cancel endpoint first if you want it stopped.

#### List and retrieve command outputs

API-backed agent runs can write files under `/awman/output`. List the files
for a command with `GET /v1/worker/commands/{id}/outputs`; fetch one with
`GET /v1/worker/commands/{id}/outputs/{path}`:

Persistent outputs require a runtime that supports host directory mounts
(Docker, Apple Containers or builtin). Sandbox runtimes do not mount or
advertise `/awman/output`; the command emits a warning about this limitation.
On Unix hosts each file is opened one path component at a time without
following symbolic links. On Windows hosts awman checks paths instead: every
component must be a plain directory or regular file (symbolic links and
junctions are refused), the resolved path must stay inside the outputs
directory, and Windows device names (`NUL`, `CON`, `COM1`, …) and names ending
in a dot or a space are neither listed nor served.

```sh
curl -sk https://localhost:9876/v1/worker/commands/<command-id>/outputs \
  -H 'Authorization: Bearer <api-key>'

curl -sk https://localhost:9876/v1/worker/commands/<command-id>/outputs/report.json \
  -H 'Authorization: Bearer <api-key>'
```

The listing is a [list response](#api-conventions): `items` holds entries with a relative `path`, `size_bytes`, `sha256` and `modified_at`. The command's totals (`{ "files", "bytes" }`) appear in `result.outputs`. A missing output directory is an empty
listing, and listing is available while a command is running. File retrieval
returns the file body with a content type inferred from its extension (or
`application/octet-stream`); files larger than 16 MiB return HTTP 413. Invalid
paths return 400, and unknown commands or missing files return 404.

Responses are downloads, including HTML and SVG, with a scriptless sandbox
policy. A listing that is busy, exceeds its work budget (100,000 directory
entries, 256 MiB of hashing, or two seconds), or observes a file changing returns
503; retry later. At most two listings run concurrently, and disconnected
requests stop their work. Totals count all regular files, including names that
cannot be addressed through a URL. If summary traversal cannot finish,
`result.outputs.incomplete: true` marks its totals as a lower bound.

Files are stored under the command's API directory and are removed with that
command's logs. The output directory has no hard quota: it has the same disk
exposure as the workspace. Files are not redacted, so agents should not write
secrets or credentials there.

`exec prompt` clears its outputs at the start of each execution attempt,
including a restart. Resumed workflows retain existing outputs; rerun steps
overwrite their own files. Parallel steps share the directory, so collisions
are last-writer-wins; use a subdirectory named after the step.

#### List commands

```sh
curl -sk "https://localhost:9876/v1/worker/commands?label=ci/job=nightly&status=running" \
  -H 'Authorization: Bearer <api-key>'
```

| Query parameter | Meaning |
|-----------------|---------|
| `session_id` | Only commands in this session |
| `status` | One of `queued`, `running`, `done`, `error`, `cancelled` |
| `label` | A [label](#labels) selector, `k=v` or `k`. Repeat the parameter to require several; all must match |
| `limit` | Page size; default 50, maximum 500 (see [List responses](#api-conventions)) |
| `cursor` | The `next_cursor` from the previous page |

Returns `{"items":[...],"next_cursor":…}`, newest first. Each entry has the same shape as `GET /v1/worker/commands/:id`. An unknown `status` or malformed selector returns HTTP 400.

---

### Context API

A **keyed repo context** is a directory of notes that you name with a key rather than deriving from a Git remote. The Context API lets a client seed it before a run and read back what agents wrote. Agents reach it through a `context(repo@<key>)` overlay or a session `context_key`; see [Keyed repo context](08-overlays.md#keyed-repo-context).

The daemon advertises `context_api` in `/v1/status` `capabilities` when these routes are available. A key matches `^[a-z0-9][a-z0-9._-]{0,127}$`; file paths are relative, use `/` separators, and may not contain `..`, `.` or empty segments, a leading `/`, a backslash, a colon, or control characters. Bad keys and paths return HTTP 400 `invalid_request`. Symbolic links are never followed, listed or served.

| Method | Path | Result |
|--------|------|--------|
| `GET` | `/v1/contexts/{key}` | A [list response](#api-conventions) of `{ path, size_bytes, sha256, modified_at }`. An unknown key is an empty list and creates nothing. Pages with `limit` and `cursor`. |
| `GET` | `/v1/contexts/{key}/files/{path}` | The file bytes, with `ETag: "<sha256>"`. A missing file returns 404 `not_found`. |
| `PUT` | `/v1/contexts/{key}/files/{path}` | The raw request body becomes the file. `201` when created, `200` when replaced; the body is the file's metadata and the response carries its new `ETag`. |
| `DELETE` | `/v1/contexts/{key}/files/{path}` | `204`; 404 `not_found` when the file does not exist. |

```sh
curl -sk -X PUT https://localhost:9876/v1/contexts/team-notes/files/architecture.md \
  -H 'Authorization: Bearer <api-key>' \
  --data-binary @architecture.md

curl -sk https://localhost:9876/v1/contexts/team-notes \
  -H 'Authorization: Bearer <api-key>'
```

Downloads are attachments served as `application/octet-stream` with a scriptless sandbox policy.

**Conditional writes.** Send `If-Match` with a `PUT` or `DELETE` so you do not overwrite a change you have not seen. Its value is the file's SHA-256 from a listing or `ETag` (quotes optional), or `*` to require that the file exists. If the file's current hash differs, or the file does not exist, the request returns HTTP 412 `precondition_failed` and changes nothing. Weak ETags (`W/…`) return 400. Without `If-Match` the write is unconditional; path and size limits still apply. A `PUT` whose parent path is an existing file returns 409 `conflict`.

**Size caps.** A file is at most 1 MiB; a key holds at most 16 MiB in at most 1,000 files. A larger request body or a write that would exceed the key's totals returns HTTP 413 `context_too_large`. A directory that an agent left over these totals also answers `context_too_large` on listing; delete files through the API to bring it back under the caps. Unconditional writes and `If-Match: *` can replace or delete an oversized agent-written file without downloading it. Hash conditions require a file within the download cap.

On Windows, context API mutations and pulled repo-context staging are unavailable until safe filesystem mutations are supported; reads remain available.

**Concurrent writers.** Requests through the API are serialized per key, so each write and its `If-Match` check are atomic. Agents running in containers write to the directory directly and are not covered by `If-Match`: when two commands use the same key read-write, the last writer wins for each file. Use `context(repo@<key>:ro)` for parallel jobs and compare listings or `context_changes` to detect a clash.

#### Command context changes

`GET /v1/worker/commands/{id}/context_changes` reports what a command did to its session's repo context (the session's `context_key` directory, or the origin-inferred one). Each item has a `path`, a `change` of `added`, `modified` or `deleted`, and, except for deletions, `size_bytes` and `sha256`. The listing pages like any [list response](#api-conventions). While the command runs it is a live comparison against the state when the command started; once the command finishes, the result is fixed and later edits do not appear. A command that has not started, a rerun's earlier attempt, and commands with no repo context return an empty list. The route returns 404 `command_not_found` for an unknown command and 503 `unavailable` when the comparison could not be recorded. A key given only in an overlay is not tracked; set the session `context_key` to track a key.

#### Workflow scratch notes

The `workflow_context` capability advertises read access to the shared notes that workflow steps write to `/awman/context/workflow`. They are read-only through the API and are available while the command runs.

| Method | Path | Result |
|--------|------|--------|
| `GET` | `/v1/worker/commands/{id}/context` | A list response of `{ path, size_bytes, sha256, modified_at }` for every regular file, with `limit` and `cursor` paging. |
| `GET` | `/v1/worker/commands/{id}/context/files/{path}` | The file bytes with a quoted SHA-256 `ETag`. |

```sh
curl -sk https://localhost:9876/v1/worker/commands/<command-id>/context \
  -H 'Authorization: Bearer <api-key>'
```

The dynamic leader's planning scratch and `exec prompt` overlays are not exposed by these routes; they serve the workflow steps' pinned invocation.

A resumed workflow reuses its invocation's scratch directory, including files from earlier attempts or commands. A rerun with a fresh invocation has a separate directory. Names must satisfy the same portable path rules as repo context; names with colons, trailing dots or spaces, reserved Windows names, or excessive depth are omitted from listings.

The notes belong to the command's workflow run, so they stay readable after the command finishes, including when it fails or is cancelled. Downloads of files over 16 MiB return 413 `context_too_large`, and a listing whose files total more than 256 MiB, takes more than two seconds, or exceeds 100,000 entries returns 503 `unavailable`. A missing file returns 404 `not_found`; unknown commands return 404 `command_not_found`; a command that did not run a workflow, or whose notes were rerun over, lists as empty. Responses are inert downloads like [outputs](#list-and-retrieve-command-outputs).

**Retention.** There is no setting for scratch-note retention; it follows the session. At daemon startup, sessions closed more than 24 hours earlier are purged (see [Session cleanup](#session-cleanup)), and the scratch notes of the purged commands are deleted with them. Closing a session, or a command ending in `error` or `cancelled`, does not shorten that period, and a long-running daemon that has not restarted keeps records longer. After the notes are removed, listing the command's notes returns an empty list rather than an error, and downloading a file returns 404 `not_found`. `awman clean` leaves scratch notes that a surviving session still uses. All invocations recorded by a command, including earlier attempts, follow this retention period. Cleanup waits until a resumed foreground or API workflow releases its scratch directory; a corrupt command pin does not prevent cleanup of other commands.

---

### Error responses

Idempotent replays preserve the originally stored response bytes. Errors cached by a server version before the `error_codes` feature may lack `code` until the key expires (24 hours).

New error responses are JSON with a human-readable `error` message and a stable, machine-readable `code`:

```json
{ "error": "Session 'ses_a1b2c3d4…' not found", "code": "session_not_found" }
```

Match on `code`, not on the `error` text. Existing messages are preserved for compatibility. Some errors carry extra fields (for example `hint`, `session_id`, `setup_status` or `blocked_command`). Errors from the HTTP framework itself — malformed JSON, an unsupported content type, an oversized body, an unknown route or a wrong method — use the same shape and retain their original HTTP status, with the codes below.

| `code` | HTTP status | Meaning |
|--------|-------------|---------|
| `unauthorized` | 401 | The `Authorization` header is missing or the key is wrong |
| `forbidden_workdir` | 403 | The session `workdir` is not allowed by the [working directory allowlist](#working-directory-allowlist). An exact entry that is a subdirectory of a checkout, a linked worktree or has a `.git` file or symlink is refused (rule `exact_workdir_not_git_root`) and the message names the enclosing repository to allow instead |
| `mount_authority_revalidation_required` | 409 | A restored session whose workdir is no longer authorized (or was created by an older awman) cannot launch commands; close it and create a new session |
| `process_scoped_setting` | 409 | A command asked for a process-wide setting (`runtime.kind`, `runtime.builtin.stateDir`, credential-refresh settings) that differs from what this daemon is running. Restart the daemon with `--set <key>=<value>` or change the global config and restart; see [Settings fixed for an awman process](07-configuration.md#settings-fixed-for-an-awman-process) |
| `invalid_request` | 400 | The request is malformed or fails validation: bad JSON, an invalid query value, an invalid label selector or `Idempotency-Key`, no session named, or a body `session_id` that disagrees with the `x-awman-session` header |
| `forbidden` | 403 | The requested operation is forbidden, including credential widening |
| `not_found` | 404 | An unknown route or missing admission resource |
| `method_not_allowed` | 405 | The route does not accept this HTTP method; see the `Allow` header |
| `request_too_large` | 413 | The request body exceeds the limit |
| `output_not_found` | 404 | The output file is unavailable |
| `output_too_large` | 413 | The output exceeds the download limit |
| `context_too_large` | 413 | A [context](#context-api) file or key is over its size caps, or a workflow note is over the download limit |
| `precondition_failed` | 412 | A context `PUT` or `DELETE` whose `If-Match` does not match the file's current hash, or names a file that does not exist |
| `conflict` | 409 | A context write whose parent path is an existing file |
| `unsupported_media_type` | 415 | The request content type is unsupported |
| `origin_not_allowed` | 403 | A request on a network listener has an `Origin` or `Sec-Fetch-*` header |
| `feature_disabled` | 503 | The route belongs to a [feature](#api-conventions) this daemon is not running |
| `config_invalid` | 422 | `POST /v1/config/reload` found a config file that fails validation; the body also carries `errors: [string]` |
| `task_not_found` / `run_not_found` / `grant_not_found` | 404 | No squad task, squad run or grant with that ID |
| `task_exists` | 409 | `POST /v1/squad/tasks` with a name already in use |
| `prerequisite_widening_refused` | 403 | A squad task or worker command asked for broader credential access than policy allows |
| `unprocessable_request` | 422 | The JSON cannot be decoded into the required request type |
| `unknown_subcommand` | 400 | The `subcommand` is not a known command (a known command that is not available over the API is `invalid_request`) |
| `unknown_flag` | 400 | `args` contains a flag the command does not accept |
| `session_not_found` | 404 | The session does not exist, or is closed |
| `session_closing` | 409 | The session is closing and rejects new commands |
| `session_not_ready` | 409 | The session's setup has not finished or has failed |
| `session_cleanup_pending` | 409 | Containers of an earlier command in the session could not be stopped; awman keeps trying. Try again later, or use another session |
| `lease_required` | 409 | The session belongs to an owner with a [lease](#session-leases), and the request does not name its epoch |
| `lease_lost` | 409 | The request's epoch does not own the session now: its lease has expired, was released or taken over, or the session has none |
| `command_not_found` | 404 | No command with that ID exists |
| `no_workflow` | 404 | The command did not run a workflow |
| `workflow_not_started` | 404 | The workflow command has not produced a snapshot yet; retry |
| `workflow_never_started` | 404 | The workflow command ended without producing a snapshot; stop polling |
| `idempotency_conflict` | 422 | The `Idempotency-Key` was already used for a different request |
| `idempotency_in_flight` | 409 | The original request with this `Idempotency-Key` is still being handled; sent with `Retry-After: 1` |
| `internal` | 500 | The server failed to complete the request |
| `unavailable` | 503 | Output listing is temporarily unavailable; retry after `Retry-After: 1` |
| `worktree_exists` | 409 | A workflow worktree for this work item already exists |
| `merge_conflict` | 409 | Merging the workflow branch conflicted |
| `merge_target_dirty` | 409 | The merge target has uncommitted changes |
| `workflow_prerequisites_unresolved` | 409 | Workflow credential prerequisites could not be resolved |
| `session_agents_invalid` | 400 | A session's [`agents`](#session-agents) list is empty, or has a malformed or repeated name |
| `session_agent_unknown` | 400 | A session's [`agents`](#session-agents) list names an agent that is not defined |
| `unknown_agent` | 404 | The requested agent is not defined |
| `agent_untrusted` | 403 | The agent definition has not been trusted |
| `agent_mode_unsupported` | 400 | The agent cannot honour the requested permission mode (stage `preflight`, exit code 2) |
| `agent_projects_disabled` | 409 | A custom agent whose definition sets `workspace.projects = false` was launched in a named project (stage `preflight`, exit code 2); the message names the definition file |
| `host_settings_budget_exceeded` | 409 | An agent's host settings are over the copy limit (stage `preflight`, exit code 2); the failure carries `details`, see [Host settings copy limits in automation](#host-settings-copy-limits-in-automation) |
| `capacity_saved_not_applied` | 409 | A capacity setting was saved but the running daemon could not apply it (stage `preflight`, exit code 1); see [Capacity saved but not applied](#capacity-saved-but-not-applied) |
| `terminal_not_found` | 404 | The terminal ID is malformed or does not name an available terminal |
| `terminal_gone` | 410 | A well-formed terminal ID is unknown, forgotten, or expired |
| `control_held` | 409 | Another viewer currently holds terminal input control |
| `input_not_allowed` | 403 | Terminal input is not allowed by the listener or command settings |
| `input_backpressure` | 429 | The agent is not reading terminal input and its input queue is full; retry later |
| `interaction_override_refused` | 400 | The requested interaction mode differs from daemon policy and overrides are disabled |

`unknown_subcommand`, `unknown_flag`, `forbidden_workdir` and the last six codes are the same values reported asynchronously in a command's `result.failure.code`, so one decoder serves both. Several of them can also be returned synchronously when a request is rejected at admission. `invalid_request`, `forbidden` and `not_found` are HTTP class codes only: a command that fails after admission reports the specific condition instead (see [Failure codes](#get-command-status)). A run whose setup actually fails uses `setup_failed`; submitting a new command to an unready session uses `session_not_ready`, because that command has not been admitted.

---

### Labels

Sessions and commands carry optional string labels, set at creation and returned on every read. Use them to tag work with your own identifiers (a job name, a pull request number) and to find it again later.

```sh
curl -sk -X POST https://localhost:9876/v1/worker/sessions \
  -H 'Authorization: Bearer <api-key>' \
  -H 'Content-Type: application/json' \
  -d '{"session_type":"remote","repo_url":"https://github.com/org/repo","branch":"main",
       "labels":{"ci/run":"4812","team/name":"payments"}}'
```

`POST /v1/worker/sessions`, `POST /v1/worker/commands` and `POST /v1/worker/runs` accept `labels` as a JSON object of strings (default `{}`). Responses that describe a session or command — `GET` detail, status and list, `GET /v1/worker/sessions/:id/queue` entries, and the `DELETE` response — always include a `labels` object, empty when there are none.

**Limits.** At most 16 labels per object. Each key and value is at most 256 UTF-8 bytes. A key is `<namespace>/<name>`: exactly one `/`, both sides non-empty, using only lowercase `[a-z0-9.-]` (for example `ci/run` or `acme.io/job`). Keys under the `awman/` namespace are reserved and refused with `invalid_request`. Labels stored before this rule (such as a dotted `acme.kind`) stay readable and can still be used in `label=` filters; only new writes are validated. Neither keys nor values may contain control characters. Empty values are allowed. Anything else returns HTTP 400 with a validation message.

**Filtering.** `GET /v1/worker/sessions` and `GET /v1/worker/commands` accept a repeatable `label` query parameter:

- `label=team/name=payments` matches objects whose `team/name` label is exactly `payments`.
- `label=team/name` matches objects that have a `team/name` label with any value.
- Repeated selectors are ANDed.

`GET /v1/worker/sessions` also accepts `status=active|closing|closed`.

**Example: reattach after a restart.** A CI wrapper that tagged its work can recover after it crashes or is rescheduled, without having stored any IDs:

```sh
# Is there still a running command for this CI run?
curl -sk "https://localhost:9876/v1/worker/commands?label=ci/run=4812&status=running" \
  -H 'Authorization: Bearer <api-key>' | jq -r '.items[0].id'

# Or find the session, then its commands
curl -sk "https://localhost:9876/v1/worker/sessions?label=ci/run=4812&status=active" \
  -H 'Authorization: Bearer <api-key>' | jq -r '.items[0].id'
```

Once you have the command ID, resume with `GET /v1/worker/commands/<id>/events` or the status endpoint, or stop it with the cancel endpoint.

---

### Idempotency keys

Network failures leave a client unsure whether a create request arrived. `POST /v1/worker/sessions`, `POST /v1/worker/commands` and `POST /v1/worker/runs` accept an optional `Idempotency-Key` header so the request can be retried safely:

```sh
curl -sk -X POST https://localhost:9876/v1/worker/runs \
  -H 'Authorization: Bearer <api-key>' \
  -H 'Idempotency-Key: ci-4812-attempt-1' \
  -H 'Content-Type: application/json' \
  -d @run.json
```

The key is 1–255 visible ASCII characters; anything else returns HTTP 400. Keys are remembered for 24 hours, per route and per API key (or shared when authentication is disabled). Two requests are the same when their JSON bodies are equivalent; for `POST /v1/worker/commands` the selected session is part of the comparison, whether it was sent as the body `session_id` or the `x-awman-session` header (the same command and session replays either way).

| Retry with the same key… | Result |
|--------------------------|--------|
| After the original completed, same body | The original status and body are replayed, with the header `Idempotent-Replayed: true`. No second session or command is created |
| Same key, different body | HTTP 422 `idempotency_conflict` |
| While the original is still being handled | HTTP 409 `idempotency_in_flight` with `Retry-After: 1` (HTTP 422 `idempotency_conflict` if the body also differs) |
| After the original returned a 5xx | Treated as a new request; nothing was stored |

Responses below 500 are replayed, including 4xx errors, except `lease_required`, `lease_lost` and `session_cleanup_pending`: those can pass, so the same key may be sent again. If the daemon restarts before the client received the response, a retry still gets the original `202` when the resource had already been created; otherwise it is processed as new. Use a fresh key for each distinct piece of work.

---

### One-shot runs

#### Start a run

`POST /v1/worker/runs` creates a session and submits a command in a single request. It replaces the sequence create session → poll `GET /v1/worker/sessions/:id` until `ready` → `POST /v1/worker/commands` → `DELETE /v1/worker/sessions/:id`.

```sh
curl -sk -X POST https://localhost:9876/v1/worker/runs \
  -H 'Authorization: Bearer <api-key>' \
  -H 'Content-Type: application/json' \
  -d '{
    "session": {
      "session_type": "remote",
      "repo_url": "https://github.com/org/repo",
      "branch": "main",
      "labels": { "ci/run": "4812" }
    },
    "command": {
      "subcommand": "exec workflow",
      "args": ["./aspec/workflows/implement-feature.toml", "--work-item", "0053"],
      "labels": { "ci/run": "4812" }
    },
    "close_on_finish": true
  }'
```

Response (HTTP 202):

```json
{ "session_id": "ses_a1b2c3d4…", "command_id": "cmd_e5f6a7b8…" }
```

`session` takes the same fields as [Create a session](#create-a-session) and `command` the same fields as [Submit a command](#submit-a-command) except `session_id` (400 `invalid_request` if supplied: the run creates and selects its own session), and both are validated before anything is created (HTTP 400, 403 or 404 as for those routes). The command is queued immediately and starts on its own once session setup reaches `ready`, so there is no readiness check and no HTTP 409 for an unready session. `Idempotency-Key` is supported.

Track the run with `GET /v1/worker/commands/<command_id>` and `GET /v1/worker/commands/<command_id>/events`.

**`close_on_finish`** (default `false`). When `true`, the session is closed as soon as the command reaches a terminal state — `done`, `error` or `cancelled` — and a remote session's clone is deleted. This also applies when setup fails or the run is cancelled before the command starts. Logs and command records are kept. With `false`, the session stays open for further commands. Once a session or run is admitted, the client disconnecting does not cancel it; the work continues and can be tracked by command ID. Cancel explicitly to stop it: a cancel that arrives before the command starts is honoured, and a cancelled one-shot run is closed only after its cleanup finishes. On daemon shutdown, awman waits for setup cancellation, cleanup and finalization before exiting.

**Setup failure.** If session setup fails (a clone error, a merge conflict, a failing ready step), the queued command never runs. It becomes `error` with exit code 1 and a structured failure:

```json
{
  "exit_code": 1,
  "outcome": "error",
  "failure": {
    "stage": "setup",
    "code": "setup_failed",
    "message": "..."
  },
  "error": "setup_error",
  "setup_error": { "stage": "clone", "message": "..." }
}
```

The legacy `error` value for a setup failure is the literal string `"setup_error"` — it is not a message. The details are in `setup_error` (the setup stage and message) and in the structured `failure`; read those. Responses can also include the deprecated `error_status` and `stage` fields. Use `failure` in new clients.

**Cancelling during setup.** `POST /v1/worker/commands/<command_id>/cancel` works while setup is still running: setup is aborted, the command ends `cancelled`, and the session is closed and any remote clone deleted — whatever `close_on_finish` is set to.

---

### Server health

```sh
curl -sk https://localhost:9876/v1/status \
  -H 'Authorization: Bearer <api-key>'
```

The response shape is shown under [`GET /v1/status`](#get-v1status). `features` maps each feature to its state (`on`, `off`, `draining`, `ephemeral`, or `degraded`) with its `running` and `queued` job counts, and `max_concurrent_jobs` is the shared daemon capacity. `GET /v1/features` returns the same states as a list, and `GET /v1/features/worker` returns one.

The `capabilities` array lists what clients can detect without relying on the server version. `workflow_state` means the server exposes live workflow snapshots through `GET /v1/worker/commands/:id/workflow`.
`command_cancel`, `labels`, `idempotency` and `runs` mean the server supports [command cancellation](#cancel-a-command), [labels](#labels), [idempotency keys](#idempotency-keys) and [`POST /v1/worker/runs`](#one-shot-runs).
`error_codes` means every error body carries a `code` ([Error responses](#error-responses)). `structured_results` means command records carry the structured [`result`](#get-command-status); `outputs` means the [outputs endpoints](#list-and-retrieve-command-outputs) exist; `event_source` means events carry `source` and the event stream accepts `?step=`; `step_activity` means `step_activity` events can appear. `command_record` means `GET /v1/worker/commands/:id` is served. `session_setup_status` means sessions carry `setup_status` and `setup_error` and `GET /v1/worker/sessions` accepts `setup_status`. `command_session_body` means `POST /v1/worker/commands` accepts `session_id` in the body. `remote_dynamic` means `--dynamic` is accepted in `args`; `workdir_roots` means workdir roots are honoured; `event_ids` means SSE frames carry `id:` and `Last-Event-ID` resumes. `resource_routes`, `feature_states`, `config_routes`, `grant_routes`, `typed_ids`, `list_pages` and `headless_interaction` mean the [route tree](#route-tree), feature states, `/v1/config*`, `/v1/grants*`, prefixed IDs, list envelopes and the `interaction` request field.

`workflow_prerequisites` advertises workflow prerequisite selection: supported
workflow runs emit a `workflow_prerequisites` report event, and unresolved
prerequisites fail with stage `workflow_prerequisites`. A grant that widens the
worker's global prerequisite policy is refused with
`prerequisite_widening_refused` unless global
`workflows.prerequisites.allowApiClientGrants` permits it. Pull workers may
also register the separate WSP feature `lease_prerequisites` for prerequisite
choices on workflow leases.

New capabilities are added to `capabilities`, and a capability stays for as long as its feature exists, so check for a capability rather than comparing versions.

Git and credential capabilities describe current API behavior:
`git_auth_failure` advertises structured Git authentication failures;
`push_retry_events` advertises `push_retry` events;
`push_retry_codes` advertises `push_unreachable` and `cancelled` push failure
codes; `session_git_auth` advertises session credential input on supported
platforms; and `command_secrets` advertises command-scoped `secrets` delivery
and event/result redaction.

---

### Workflow state

API-mode `exec workflow` commands launch available steps automatically and
finish when the last step completes. A failed step is retried once, then fails
the command (`error`); a step with `abort_on_failure` aborts it. No interactive
confirmation is required.

When a workflow starts, the worker feature snapshots its `WorkflowState` to
`workflow.state.json` in that command's API directory. The snapshot is updated
atomically as the state changes. For an ordinary workflow, the first snapshot
exists before setup runs. With `--dynamic`, it exists after the leader's
workflow design validates and before setup runs. The local engine state is
also stored under `$GITROOT/.awman/workflows/`. Snapshot write errors are logged
without failing the command; the last successfully written snapshot remains.
On Windows, readers should close their file handles between reads so sharing
locks do not prevent replacement. Command status remains authoritative.

For worktree merge-back, `--on-dirty-merge-target` accepts `ask`, `commit`,
`stash`, or `fail`; `--on-merge-failure` accepts `ask`, `agent`, or `keep`.
API headless defaults are `fail` for a dirty merge target and `keep` after a
merge failure. See [Worktree merge-back](05-workflows.md#worktree-merge-back)
for what each choice does. These policies apply at final merge-back. The API
still automatically commits changes already present before creating a worktree;
start from a clean checkout to avoid that existing preparation behavior.

#### Existing worktrees

When the worktree for a run already exists, an API `exec workflow` **fails by
default**: the command ends with status `error`, exit code 1 and HTTP 409, and
the message names the worktree path and branch. Nothing on disk is changed, and
this applies even when a saved workflow state would otherwise be resumed. Pass
`--on-existing-worktree` in the command's arguments to choose instead:

- `resume` continues in the existing worktree and branch.
- `recreate` deletes the worktree, its branch and every commit on that branch,
  then starts fresh.
- `fail` is the default.

See [Worktrees](05-workflows.md#worktrees). Worktrees live under
`~/.awman/worktrees/<repo-name>-<hash>/` on the server. A retained checkout is reported as `result.worktree_path` in the completed command. This includes failures after worktree preparation; a checkout removed after a successful squash merge is omitted. Resuming verifies that the checkout's Git pointer and registration still belong to this repository.

#### Get workflow state

```sh
curl -sk https://localhost:9876/v1/worker/commands/<command-id>/workflow \
  -H 'Authorization: Bearer <api-key>'
```

Returns the current workflow view for the given command. The response retains
the persisted `WorkflowState` fields and adds client-ready fields at read time;
it does not change the local workflow state file.

```json
{
  "schema_version": 4,
  "invocation_id": "d2b50c8e-5bd0-4da6-9e19-0ed469d33f6d",
  "workflow_name": "implement-feature",
  "workflow_hash": "a41f…",
  "work_item": 132,
  "steps": [
    { "name": "plan", "depends_on": [], "agent": "codex", "model": "gpt-6", "index": 0, "stage": 0, "status": "succeeded", "step_attempt": 1 },
    { "name": "docs", "depends_on": ["plan"], "index": 1, "stage": 1, "status": "running", "step_attempt": 1 }
  ],
  "stages": [["plan"], ["docs"]],
  "step_states": {
    "plan": "Succeeded",
    "docs": { "Running": { "container_id": null } }
  },
  "completed_steps": ["plan"],
  "current_step_index": 1,
  "started_at": "2026-10-27T12:00:00Z",
  "updated_at": "2026-10-27T12:05:00Z",
  "phase": "main",
  "current_phase": "Main",
  "setup_completed": true,
  "teardown_completed": false,
  "setup_step_states": [
    { "description": "run_shell: prepare", "status": "Succeeded", "state": "succeeded" }
  ],
  "teardown_step_states": [
    { "description": "run_shell: verify", "status": "Pending", "state": "pending" }
  ]
}
```

The response retains `step_states` and adds `stages`, an array grouping step
names by dependency stage. Each `steps` entry adds its definition-order
`index`, dependency `stage`, snake_case `status` (`pending`, `running`,
`succeeded`, `failed`, `cancelled` or `skipped`), and `step_attempt` after the
step has launched. Failed steps may also include `exit_code` and `error`. Once
a step has launched, `container` is the runtime container name of its latest
launch: the same value events carry in `source.container`, kept after the step
finishes. A running step also includes `container_id`, the runtime's
container ID. Other top-level fields such as `step_attempts` and
`step_containers` are the engine's own bookkeeping; read the per-step fields
instead. Setup and teardown progress remains
in `setup_step_states` and `teardown_step_states`, whose entries gain a
snake_case `state` (`pending`, `running`, `succeeded`, `failed`, `remediating`
or `skipped`). The added top-level `phase` is snake_case (`setup`, `main`,
`teardown` or `done`).

Both phase-step arrays contain the full ordered plan before their phase starts,
including pending entries. Instance workflow overviews expose the same complete
lists in snapshots and updates, so clients can show every teardown step before
the first one runs. Repeated descriptions remain separate entries in plan order.

The legacy `current_phase`, `step_states`, and phase-entry `status` fields
remain in their persisted representation for compatibility. `WorkflowState`
has no top-level workflow status property; monitor command status or the final
`command_status` event for command completion.
The legacy enum values use Serde's externally tagged representation: unit
variants are strings such as `"Succeeded"`, and data variants are one-key
objects, as in `{"Running":{"container_id":null}}` or
`{"Failed":{"exit_code":1,"error_message":"step failed"}}`. Legacy
phase-entry `status` values are `"Pending"`, `"Running"` (without a
container ID), `"Succeeded"`, `{"Failed":{"error":"reason"}}`, or
`{"Remediating":{"attempt":1,"of":2}}`; agent steps additionally use
`"Cancelled"` and `"Skipped"`. There is no derived workflow-level status;
monitor command status or the final `command_status` event for command
completion.

Always also watch `GET /v1/worker/commands/{command_id}` or `command_status` events.
A command can end before its workflow starts, or fail while the most recent
snapshot still shows a phase short of Done. A Done workflow snapshot also
precedes worktree merge-back, whose failure can still fail the command.
On restart, completed work is retained, but interrupted steps can reset to
Pending and phase steps can rerun; status progression is not strictly monotonic
across retries or resumes.

**Response codes:**

| HTTP status | Meaning |
|-------------|---------|
| 200 | Workflow state found; body contains the persisted state plus computed workflow-view fields |
| 404 `command_not_found` | No command with that ID exists |
| 404 `no_workflow` | The command exists but did not run a workflow (e.g. `exec prompt` or `chat`) |
| 404 `workflow_not_started` | An `exec workflow` command is queued or running, but no workflow snapshot exists yet |
| 404 `workflow_never_started` | The workflow command ended before producing any snapshot; stop polling |
| 401 | Missing or invalid API key (same auth middleware as all other endpoints) |

**Polling for live workflow progress:**

Poll this endpoint at your preferred interval to track a running workflow. The state file is updated atomically on every step transition, so polls never observe a partial or corrupted state.

```sh
SERVER=https://localhost:9876
KEY=<your-api-key>

# Poll workflow progress until this command execution stops
while true; do
  RESP=$(curl -sk "$SERVER/v1/worker/commands/$CMD/workflow" \
    -H "Authorization: Bearer $KEY")
  PHASE=$(echo "$RESP" | jq -r '.phase // .current_phase')
  echo "Workflow phase: $PHASE"
  COMMAND=$(curl -kfsS "$SERVER/v1/worker/commands/$CMD" \
    -H "Authorization: Bearer $KEY") || break
  STATUS=$(echo "$COMMAND" | jq -r '.status')
  case "$STATUS" in
    done|error|cancelled)
      OUTCOME=$(echo "$COMMAND" | jq -r '.result.outcome // .status')
      echo "Command outcome: $OUTCOME"
      break ;;
  esac
  sleep 5
done
```

If the endpoint returns HTTP 404 with `code` `workflow_not_started`, the
workflow state has not been created yet; retry while the command remains queued
or running. `workflow_never_started` means that execution has ended
without a workflow snapshot. A `no_workflow` response means the command did not
run a workflow. If a workflow state was previously returned and later becomes
404, the state was removed; stop polling.

---

## Full example: session lifecycle

```sh
SERVER=https://127.0.0.1:9876
KEY=<your-api-key>   # created locally with awman daemon api keys.create
AUTH="Authorization: Bearer $KEY"

# 1. Create a session and wait until its setup is ready
SESSION=$(curl -sk -X POST "$SERVER/v1/worker/sessions" -H "$AUTH" \
  -H 'Content-Type: application/json' \
  -d '{"workdir":"/home/user/my-project"}' | jq -r .id)
until [ "$(curl -sk "$SERVER/v1/worker/sessions/$SESSION" -H "$AUTH" | jq -r .setup_status)" = ready ]; do
  sleep 2
done

# 2. Submit a command
CMD=$(curl -sk -X POST "$SERVER/v1/worker/commands" -H "$AUTH" \
  -H 'Content-Type: application/json' \
  -d '{"session_id":"'"$SESSION"'","subcommand":"exec workflow","args":["./aspec/workflows/implement-feature.toml"]}' \
  | jq -r .command_id)

# 3. Poll until terminal (queued -> running -> done | error | cancelled)
while true; do
  STATUS=$(curl -sk "$SERVER/v1/worker/commands/$CMD" -H "$AUTH" | jq -r .status)
  echo "Status: $STATUS"
  case "$STATUS" in done|error|cancelled) break ;; esac
  sleep 10
done

# 4. Print the captured output from the JSON event snapshot
curl -sk "$SERVER/v1/worker/commands/$CMD/events?format=json" -H "$AUTH" \
  | jq -r '.events[] | select(.payload.type == "stdout_line" or .payload.type == "stderr_line") | .payload.data'

# 5. Close the session
curl -sk -X DELETE "$SERVER/v1/worker/sessions/$SESSION" -H "$AUTH"
```

For a single task without a server, `awman exec prompt "…" --headless` runs locally and exits with the agent's exit code. Going through the API instead records the run durably and makes it visible to other clients.

---

## Storage layout

Daemon files live under `data/daemon/`, and worker session files under `api/`, in the awman home (`$AWMAN_HOME`, default `~/.awman`):

```
$AWMAN_HOME/data/daemon/
  awman.log                        # daemon log
  awman.lock                       # locked while a daemon runs; never delete
  awman.start.lock                 # locked briefly during startup and checks; never delete
  awman.pid                        # the daemon's process ID, for information only
  api_keys.json                    # named key hashes; plaintext keys are never stored
  tls/cert.pem, tls/key.pem        # network-listener TLS certificate and key

$AWMAN_HOME/api/
  sessions/
    <ses_id>/
      setup_state.json             # session setup progress
      <repository-folder>/         # remote sessions only: the clone, deleted on close
      commands/
        <cmd_id>/
          output.log               # combined stdout+stderr (written incrementally)
          events.log               # structured events served by /events
          output/                  # files the agent wrote to /awman/output
          workflow.state.json      # workflow commands only
          completion.json          # recorded completion, used for restart recovery
          cleanup.json             # pending workflow cleanup; removed after completion
```

The shared SQLite database is stored separately at
`$AWMAN_HOME/data/awman.db`.

For what the lock files do, see [One daemon per data folder](16-daemon.md#one-daemon-per-data-folder).

`workflow.state.json` is the snapshot served by [Get workflow state](#get-workflow-state). It is written atomically and uses the same JSON structure as the local workflow state in `$GITROOT/.awman/workflows/`.

`awman.db` holds worker session and command records (and squad task and run records): the session and command fields described in this guide, plus labels. It is the authoritative record of activity; the per-command files hold raw output. Neither is deleted when a session is closed (see [Session cleanup](#session-cleanup)).

---

## Daemon configuration

Worker and network settings live in the `daemon` section of global config (`$AWMAN_HOME/config.json`, default `~/.awman/config.json`). All fields are optional; see [Configuration](07-configuration.md#reference-all-keys) for the full reference.

```json
{
  "daemon": {
    "maxConcurrentJobs": 8,
    "verboseSetup": true,
    "network": {
      "listeners": {
        "default": {
          "enabled": true,
          "listen": "127.0.0.1:9876",
          "transport": "tls",
          "features": ["worker"]
        }
      }
    },
    "features": {
      "worker": {
        "push": {
          "interaction": "headless",
          "allowOverride": true,
          "workDirs": {
            "allow": ["/home/user/my-project", "/home/user/other-project"],
            "roots": ["/srv/repos"]
          }
        }
      }
    }
  }
}
```

| Key | Meaning |
|-----|---------|
| `daemon.maxConcurrentJobs` | Shared maximum number of daemon jobs running at once (default 8). Live: `awman config set` applies it to a running daemon. |
| `daemon.network.listeners.<name>.listen` | `host:port` the named listener binds. Restart required. |
| `daemon.verboseSetup` | Log full session-setup output at `info` level (default `false`). |
| `daemon.features.worker.push.workDirs.allow` | Exact working directories clients may use. |
| `daemon.features.worker.push.workDirs.roots` | Directories whose direct-child Git repositories clients may use. |
| `daemon.features.worker.push.interaction` | `headless` (default) or `interactive`: how API commands run when the request does not say. |
| `daemon.features.worker.snapshotMethod` | How new [workspace snapshots](#workspace-snapshots) are stored: `git-refs`, the default and only method. |
| `daemon.features.worker.push.allowOverride` | Whether a request's `interaction` may differ from the setting above (default `true`). |

```sh
awman config set --global daemon.features.worker.enabled true
awman config set --global daemon.features.worker.push.workDirs.allow "/home/user/my-project,/home/user/other-project"
awman config set --global daemon.features.worker.push.workDirs.roots "/srv/repos"
```

See [Working directory allowlist](#working-directory-allowlist) for what qualifies as a direct child of a root. Live settings apply automatically when you change them with `awman config set`; changing a named listener's `listen` address needs a restart.

---

## Security

API mode preserves all of awman's container isolation guarantees: every agent runs inside a container on the configured runtime, never directly on the host.

The network listener enforces named API key authentication on every request. The plaintext key is returned once by `awman daemon api keys.create`; only its hash is stored. See [Authentication](#authentication) for the key lifecycle.

The working directory allowlist is the secondary access control on the server: even a client that presents a valid API key can only create sessions in pre-approved directories.

The network listener binds to `daemon.network.listeners.<name>.listen` and uses TLS. See [The daemon](16-daemon.md#network-listener) for configuration and listener security.

---

## Session cleanup

At server startup, awman automatically purges sessions that were closed more than 24 hours ago once their commands and cleanup have finished. Their rows are removed from `$AWMAN_HOME/data/awman.db` along with all associated command records. The on-disk output logs and workflow snapshots in `~/.awman/api/sessions/<session-id>/` are **not** deleted — they remain for audit purposes, but the API no longer serves a snapshot after its command row is purged. To reclaim the space, run [`awman clean`](13-cleaning-up.md) on the server.

The cleanup runs once, before the server accepts connections, and logs each purged session at `INFO` level. Sessions closed within the last 24 hours are not touched.

[`awman clean`](13-cleaning-up.md) is separate and applies no 24-hour period. It can delete the whole directory of a closed or purged session, including its command logs and output files, after you review and confirm the list. A purged session needs a purge record. Older directories without one are kept. It keeps every session directory while a daemon is running, so stop the daemon first. It also keeps a session with unfinished commands or cleanup, a resumable workflow, or a clone holding unpublished work. Copy any records you need for audit before confirming.

---

## Graceful shutdown

On `SIGTERM` or `SIGINT`, the daemon stops accepting new work and drains running commands without a time limit. `awman daemon stop` waits for that drain; `--now` cancels running work. A second shutdown signal escalates a drain to cancellation. Shutdown start and completion are logged.

---

## API edge cases

Cases not covered in the sections above:

| Situation | Behaviour |
|-----------|-----------|
| A `workDirs.allow` path does not exist at startup | Startup refused; create the directory first |
| A `workDirs.roots` path does not exist at startup | Warning logged; the root is checked again on each request |
| A `workDirs.roots` entry is itself inside a Git repository | Startup refused (exit 2); use `workDirs.allow` for a single repository |
| `exec workflow` with `{{work_item_content}}` and no `--work-item` | Warning; placeholder is rendered as an empty string; the workflow continues |
| Bare `"subcommand": "exec"` (action in `args`) | HTTP 400 `invalid_request`; use `exec prompt` or `exec workflow` as the `subcommand` |
| Session closed between listing it and submitting a command | HTTP 404 `session_not_found` |
| `GET /v1/worker/sessions?status=active` with no active sessions | HTTP 200 `{"items":[],"next_cursor":null}` |
| `GET /v1/worker/commands/:id/workflow` for a paused workflow | HTTP 200; keep polling, since the workflow can resume |

---

## Worker lease and event conventions

`GET /v1/worker/servers` accepts `limit` and `cursor`, and every returned `next_cursor` can be followed. To test for leases that still need credentials, request `/v1/worker/leases?server=NAME&state=active&limit=1`; the default lease list also includes ended history.

The production daemon registers linked work servers and runs automatic and manual claims on its worker share. Pull routes remain local-only. Unsupported lease execution requirements are released as ineligible; see [Workers and Work Servers](17-workers-and-work-servers.md#running-pulled-work). Expiry or revocation fences execution, events, credentials, push and result reporting together.

SSE, `?format=json` and WSP forward the same public event projection: `emitted_at` is an RFC 3339 UTC timestamp, and `payload.type` is snake_case. Stored older logs with `timestamp` and Rust-style tags such as `StdoutLine` are read compatibly and projected on replay. Clients should accept the public spelling for new streams.

## Automation, turns and terminals

Automation lets a local program own an agent's whole lifecycle: start it with a settings
profile, learn when it is ready, hand it tasks one turn at a time and see exactly how
much awman could verify. It is available only to the **local owner** of the daemon —
through the owner-only socket or named pipe. Requests from a network listener, a
forwarded/relayed hop or a work server are refused with HTTP 403 `forbidden`. Remote TCP integration with
automation is not qualified.

**Idle chat versus a task.**

| Goal | Request |
|------|---------|
| An idle agent terminal that waits for turns | `subcommand: "chat"`, `interaction: "interactive"`, args `--automation` and `--settings-profile NAME` |
| An agent that starts with a task | `subcommand: "exec prompt"` with a non-blank prompt (or work item), `--settings-profile NAME`, and `--automation` |

```json
{"session_id":"ses_…","subcommand":"chat","interaction":"interactive",
  "args":["--automation=require_full","--settings-profile","ci","--agent","claude"]}
```

`chat` is otherwise refused for API callers. Over the API it requires `--automation`,
`--settings-profile` and interactive mode; a missing piece or `--headless` is
`400 invalid_request`. `exec prompt` always needs a non-blank task, even with
`--automation` and `interaction: "interactive"`: an empty one is `400 invalid_request`
before any image, profile or agent work, with a hint to use `chat` for an idle terminal.
With `interaction: "interactive"` the initial task is held by awman and submitted exactly
once, after the agent reports readiness. With `interaction: "headless"` it is delivered
through the provider's one-shot entrypoint, which must produce the agent's structured
result. `--automation` takes an optional value only with `=`: `--automation` and
`--automation=auto` prefer native lifecycle status and fall back to OSC 7501 status
reports; `--automation=require_full` requires full native status before every automated
task delivery. `flags_applied.automation` is `"auto"`, `"require_full"` or `null`, and
`flags_applied.agent_session`, `settings_profile` and the resolved native start mode and
workspace access are reported alongside. An unknown or conflicting value is
`400 invalid_request`.

[aw](03-agent-sessions.md#aw-agent-wasm) offers best-effort terminal automation only: use `interaction: "interactive"`. `require_full` and headless automation are refused for it. The API's default `--yolo` applies to aw as to every agent. A manifest in the session's repository must already have been approved on the server with `awman ready --agent aw` and the same agent flags and overlays; otherwise the command fails with `aw_manifest_untrusted`.

**Discovering support.** `GET /v1/status` lists the capabilities `settings_profiles`,
`native_session_resume`, `agent_capabilities`, `agent_automation`, `terminal_turns`,
`automation_results` and `agent_turn_records`, plus the event kinds `agent_state`,
`agent_identity`, `agent_turn_started` and `agent_turn_completed`. These say the
operations exist, not that every agent supports them on this runtime.
`GET /v1/worker/sessions/{id}/agent-capabilities` (owner-local) returns one record per
agent visible to that session: its native plan routes, headless and terminal turn
support, native resume, whether settings profiles apply, and the credential
live-update routes. It starts no agent and contacts no provider; support fields that only
a running agent can prove are `null` until observed. Credential live update and restart
are not advertised (see [Credentials during long sessions](03-agent-sessions.md#credentials-during-long-sessions)),
and `ready --prepare-only` is an ordinary `ready` flag, not a separate capability.

**Terminal lifetime.** The daemon owns the agent's terminal. It keeps running with no
viewer attached, so you can close your connection and reconnect. It ends when the agent
exits, the command is cancelled, or the owner sends `close_execution`. Reconnecting
shows the current screen and `automation_state`; it never replays earlier turns,
resubmits a task or takes input control. A daemon restart does not resume the execution:
it is recorded as `execution_lost` (or `delivery_unknown` if a task was reserved but its
delivery was never observed) and is never re-queued. `result.automation.native_session_id`
is the agent's conversation if it was seen before the restart, and `null` otherwise.
Resume it with `--agent-session` in a new command, with the same `secrets` if the lost
command had any; see [Resuming after a crash](03-agent-sessions.md#resuming-after-a-crash).

**Terminal protocol.** Terminal WebSockets use the single `awman.terminal.v1`
subprotocol; there is no negotiation and no second codec. In addition to the frames
above, the server may send:

| Frame | Meaning |
|-------|---------|
| `automation_state` | The execution's current snapshot: `execution_id`, `provider`, `provider_version`, `native_session_id`, `automation_mode`, `minimum_status_support`, `state`, `revision`, `active_turn_id`, `native_start_mode`, `workspace_access`, `status_support`, `status_source`, `status_reason`, `capabilities` (nullable fields are present as `null`) |
| `turn_accepted` | A submitted turn was admitted: `request_id`, `execution_id`, `turn_id`, `status_support`, `status_source` |
| `turn_result` | The turn finished: `request_id`, `execution_id`, `turn_id`, `result` |
| `execution_closed` | A `close_execution` finished: `request_id`, `execution_id`, final command `result` |
| `execution_replaced` | A new execution continues in the same terminal (reserved for credential-driven restarts, which are not currently offered) |
| `operation_error` | A correlated refusal: `request_id`, `code`, `error` |

The client sends `submit_turn` (`request_id`, `execution_id`, `expected_revision`,
`prompt`) and `close_execution` (`request_id`, `execution_id`, `expected_revision`).
`request_id` is a UUID you choose; a repeat of the same request returns the original
outcome without a second delivery, and the same ID with different content is
`idempotency_conflict`. `expected_revision` is the `revision` of the `automation_state`
you acted on; a mismatch is `stale_revision`, and an ended or replaced execution is
`stale_execution`. A prompt is at most 64 KiB. Only the owner holding input control
(`take_control`) can submit; others get `input_not_allowed`. Typing into the terminal by
hand while a turn is active is refused. A turn result does not replace the terminal's
final `exit` frame. Work-server terminal relays carry only the ordinary frame
subset.

**Readiness and refusals.** `state` moves through `starting`, `unknown`, `ready`,
`submitting`, `working`, `blocked_auth`, `blocked_permission`, `blocked_input`,
`stopping` and `ended`. A task is delivered only in `ready`; a request in another state is
`agent_not_ready` (HTTP 409 where it is a request). `status_support` is `full` (native
lifecycle events), `best_effort` (OSC 7501 reports) or `none`. Under
`--automation=require_full`, a confirmed missing native lifecycle facility is
`status_support_insufficient`, and one that has not arrived by
`agents.automation.startupTimeout` is `startup_timeout`; neither writes any input. The
requirement is rechecked before each delivery, so it guards admission, not completion:
a turn delivered at full support is never withdrawn if the source is later lost, and its
result truthfully reports what could be verified. An uncertain delivery is never retried.
Where an agent's native lifecycle records are not available, awman reports
`best_effort` status and `require_full` refuses rather than guess.

**Turn results.** `turn_result.result` has `status` (`completed`, `completed_unverified`,
`failed`, `cancelled`, `delivery_unknown`), `status_support`, `readiness_source`,
`completion_source` (`native`, `none`), `completion_verified`, `native_turn_id`,
`final_message` (an empty verified answer is `""`; an unverified one is `null`),
`output_status` (`complete`, `incomplete`) and `failure`. A command result carries
`automation`: `execution_id`, `native_session_id`, `last_turn_id`, `native_start_mode`,
`workspace_access`, `status_support` (the weakest tier seen), `completion_verified`,
`output_status` and `cleanup_status` (`complete`, `pending`, `failed`). `GET
/v1/worker/commands/{id}` and the events stream carry the same execution, native
conversation ID and snapshot, and `GET /v1/worker/commands/{id}/turns` pages the turn
records (ascending command-wide ordinal, `limit` default 50, max 200, opaque `cursor`).
Failure codes you may see in `result.failure` or a frame: `agent_mode_conflict`,
`agent_mode_unsupported`,
`native_capability_unavailable`, `native_session_not_found`, `credentials_changed`,
`settings_profile_busy`,
`agent_not_ready`, `stale_execution`, `stale_revision`, `startup_timeout`,
`status_support_insufficient`, `delivery_unknown`, `agent_turn_failed`,
`agent_protocol_error`, `runtime_wait_failed`, `output_incomplete`, `cleanup_timeout` and
`execution_lost`. `credentials_changed` (`error_status` 409) means that the conversation
exists but can't be resumed: a credential of its interrupted run changed, or its secrets
were not sent again ([Resuming after a crash](03-agent-sessions.md#resuming-after-a-crash)).

**Cancellation and deadlines.** Cancelling the command stops the owned agent within
`agents.automation.cancelTimeout` — an interrupt first, then a forced stop of only that
agent's own resources. Remaining output is collected for at most `outputDrainTimeout`;
if it is not finished the result says `output_status: "incomplete"`. If cleanup cannot be
confirmed, `cleanup_status` is `pending` and the profile stays `closing`. These are
distinct from the first-byte grace period used by ordinary API runs, which automation
launches do not use; the only startup deadline is `startupTimeout`. Output, lifecycle
events and results are redacted of secrets before they are stored or sent.

`agents profile list`, `close` and `delete` are likewise owner-local operations over the
API.

---

# Remote mode

`awman remote` is a command-line client for an awman API server. It creates and closes sessions, submits `exec prompt` and `exec workflow` commands, and streams their output to your terminal. It runs from the CLI or the TUI command box, and takes the same flags in both.

---

## Overview

One machine runs `awman daemon start` with the worker feature enabled (the _remote host_); developers or pipelines run `awman remote` (the _client_). The remote host manages all sessions and containers.

```
Client                                           Remote host
──────                                           ───────────
awman remote exec workflow my.toml -f ──────────► POST /v1/worker/commands
                                                 ◄── SSE stream: log output
                                                 ◄── `event: done` when the command ends
```

| Command | What it does |
|---------|-------------|
| `awman remote session start` | Create a session on the remote host and wait until it is ready |
| `awman remote exec workflow <file>` | Submit a workflow to a session |
| `awman remote exec prompt <prompt>` | Send a one-shot prompt to a session |
| `awman remote session kill <session-id>` | Close a session |

The network listener uses TLS and binds to `daemon.network.listeners.<name>.listen`. See [The daemon](16-daemon.md#network-listener).

---

## Connecting to a remote host

A **remote target** is a named server address plus its API key, stored under `remote.targets` in your global config. Every `remote` subcommand (and `awman daemon api`) uses one target:

| Priority | Source |
|----------|--------|
| 1 | The global `--remote <target>` flag |
| 2 | `remote.default` in `~/.awman/config.json` |

With neither set, the command fails and names `--remote` and `remote.default`. A name that is not in `remote.targets` fails naming `remote.targets.<name>`. Define a target and make it the default once:

```sh
awman config set --global remote.targets.build.url https://127.0.0.1:9876
awman config set --global remote.default build
```

---

## API key authentication

The key belongs to the target, so it is only ever sent to that target's URL:

```sh
awman config set --global remote.targets.build.apiKey <your-api-key>
```

The key is a sensitive setting: `awman config show` masks it. For CI, supply the target without a file through the derived environment variables (the target name is upper-cased, `-` becomes `_`):

```sh
export AWMAN_REMOTE_TARGETS_BUILD_URL=https://127.0.0.1:9876
export AWMAN_REMOTE_TARGETS_BUILD_API_KEY=<your-api-key>
export AWMAN_REMOTE_DEFAULT=build
```

Environment variables are visible to other processes of the same user (for example `/proc/<pid>/environ` on Linux). In sensitive contexts prefer the config file with restricted permissions (`chmod 600 ~/.awman/config.json`).

---

## `awman remote session start`

Creates a session on the remote host, prints setup progress, and returns once the session is `ready` (or fails if setup fails).

```sh
# Local session: a directory on the remote host that is on its allowlist
awman remote session start --workdir /home/user/my-project

# Remote session: the server clones the repository
awman remote session start --type remote \
  --repo-url https://github.com/org/my-project --branch main
```

| Flag | Description |
|------|-------------|
| `--type local\|remote` | Session type (default `local`) |
| `--workdir <path>` | Required for `local`: an absolute path on the remote host, allowed by its [working directory allowlist](#working-directory-allowlist) |
| `--repo-url <url>` | Required for `remote` |
| `--branch <name>` | Optional for `remote` |
| `--remote <target>` | Global flag: the [remote target](#connecting-to-a-remote-host) to use |

On success awman prints `Session created: <id>`, the setup stages, the same ready summary box `awman ready` draws, and finally on stdout:

```
Session ses_a1b2c3d4e5f67890abcdef1234567890 created via https://127.0.0.1:9876 [ready].
```

To capture the ID in a script: `SESSION=$(awman remote session start --workdir … | awk '/ created via / {print $2}')`. For `base_ref`, `merge_refs` or `push`, create the session through the [HTTP API](#create-a-session).

---

## `awman remote exec workflow`

Submits a workflow file to a ready session. The path is resolved on the remote host, relative to the session's working directory.

```sh
# Submit; print the command ID and return
awman remote exec workflow aspec/workflows/implement-feature.toml --session abc123

# Stream output until the command finishes
awman remote exec workflow aspec/workflows/implement-feature.toml --work-item 0042 --session abc123 -f
```

| Flag | Short | Description |
|------|-------|-------------|
| `--session <ID>` | | Session ID on the remote host. Falls back to `AWMAN_REMOTE_SESSION` |
| `--follow` | `-f` | Stream output until the command completes |
| `--remote <target>` | | Global flag: the remote target (default `remote.default`) |
Every other flag is an [`exec workflow`](#awman-exec-workflow-path--awman-exec-wf-path) flag, and every one you pass is sent to the server, which runs `exec workflow` with it: `--work-item`, `--agent`, `--model`, `--yolo`, `--auto`, `--plan`, `--overlay`, `--agent-flag`, `--dynamic` and `--leader`, the `--on-…` choices, the `--prerequisite-…` grants and `--check-prerequisites`. Paths in them (`--overlay`, the workflow file) are paths on the remote host, and `--agent-flag` replaces the remote host's `agents.flags` entry for the run. To change a setting for one run, add `--set key=value` (for example `--set workflows.maxConcurrentSteps=4`); it is forwarded to the server. The server then applies its API defaults (headless, and `--yolo` unless you passed `--plan` or `--auto`); see [Submit a command](#submit-a-command).

Two `exec workflow` flags are not available, because they describe the local run: `--worktree` (the server decides; its API default `--yolo` implies one) and `--json` (the server reports the result; read it with `GET /v1/worker/commands/<id>`). Passing either is an unknown-flag error.

With `--dynamic`, omit the workflow path; the server's leader agent designs the workflow for the required `--work-item`:

```sh
awman remote exec workflow --dynamic --work-item 0042 --session abc123 -f
```

Without `--session` or `AWMAN_REMOTE_SESSION`, the command fails with ``no remote session id; pass --session <id> or run `awman remote session start` first``.

### Live log streaming (`--follow`)

Without `--follow`, awman prints `Command submitted: <id>` and returns. With `--follow`, it streams the command's events: stdout and stderr lines go to the matching stream (prefixed with `[step]` once more than one workflow step has produced output), and status, step and phase transitions are printed as `[...]` lines. When the command ends it prints a final line on stdout:

```
Command cmd_e5f6a7b8…: workflow (session abc123) via https://127.0.0.1:9876 [done].
```

- A command that already finished is replayed in full, then the final line is printed.
- If the stream ends before the command finishes (a dropped connection, or a proxy closing an idle one), awman reconnects up to 5 times, after 2, 4, 8, 16 and 30 seconds, and resumes after the last event it printed (`Last-Event-ID`): no output is repeated and the command is never resubmitted. Each attempt prints a warning, and an attempt that delivers new output resets the count.
- If every reconnect fails, awman prints `Follow incomplete: …` with the status command to check the job, and exits non-zero (the remote's exit code if known, else 1) even if the job later finishes. Events it cannot decode are skipped and reported once at the end (`N events could not be decoded`); a single event larger than 16 MiB stops the follow with `remote protocol error` and is not retried.
- **Ctrl-C** detaches immediately, even when the job is silent. It sends no cancel request: the command keeps running on the server and its status is reported as unknown. Check it with the status command awman prints when the follow ends.
- With `--follow`, awman exits with the remote command's result: `0` when it finished `done`, the command's own exit code when that is non-zero, and `1` when it failed or was cancelled without one, or when following stopped before it finished (Ctrl-C, a lost connection). Without `--follow`, a successful submit exits `0`.
- **Error codes and exit values are preserved.** A command that fails on the host reports the host's own error `code` and exit value to the client, including a code this client does not know: the code and message are shown unchanged and the exit value is kept when it is a valid process exit status (for example `2`, `4` or `130`). A client that returns the failure over HTTP maps a code it does not know to `500`, never to a caller-error status just because the remote exit value was `2` or `4`.

---

## `awman remote exec prompt`

Sends a one-shot prompt to a ready session. Session resolution, `--follow` and its exit code work as for `remote exec workflow`. Every [`exec prompt`](#awman-exec-prompt-prompt) flag you pass (`--agent`, `--model`, `--work-item`, `--yolo`, `--plan`, `--overlay`, `--agent-flag` and the rest) is sent to the server. Put flags before the prompt: everything after the prompt's first word is part of the prompt. The server resolves `--work-item` against its own session repository and configuration.

```sh
awman remote exec prompt "Fix the failing tests" --session abc123 --follow
```

---

## `awman remote session kill`

Closes a session on the remote host. A running command is allowed to finish; see [Close a session](#close-a-session).

```sh
awman remote session kill ses_a1b2c3d4e5f67890abcdef1234567890
```

On success awman prints `Session <id> killed.` A session the server does not know is treated as already closed.

---

## Remote client configuration

Remote settings live under `remote` in the global config (`~/.awman/config.json`):

```json
{
  "remote": {
    "default": "build",
    "targets": {
      "build": {
        "url": "https://127.0.0.1:9876",
        "apiKey": "a3f8b2c1...64-char-hex..."
      }
    }
  }
}
```

| Key | Meaning |
|-----|---------|
| `remote.default` | Name of the target used when `--remote` is not given |
| `remote.targets.<name>.url` | The server address for that target |
| `remote.targets.<name>.apiKey` | The key sent only to that target (sensitive) |

---

## Full example: CI pipeline

```sh
export AWMAN_REMOTE_TARGETS_BUILD_URL=https://127.0.0.1:9876   # tunnelled to the build host
export AWMAN_REMOTE_TARGETS_BUILD_API_KEY=<your-api-key>
export AWMAN_REMOTE_DEFAULT=build

SESSION=$(awman remote session start --type remote \
  --repo-url https://github.com/org/my-project --branch main \
  | awk '/ created via / {print $2}')
awman remote exec workflow aspec/workflows/implement-feature.toml \
  --work-item 0042 --session "$SESSION" --follow | tee workflow.log
awman remote session kill "$SESSION"
```

For a pre-provisioned, long-lived session, set `AWMAN_REMOTE_SESSION` instead of passing `--session`.

---

## Remote edge cases

| Situation | Behaviour |
|-----------|-----------|
| Remote host unreachable | Fails after a 10-second connect timeout |
| Session not ready yet | HTTP 409 `session_not_ready`; wait for `remote session start` to report ready |
| Session closed or unknown on `remote exec` | HTTP 404 `session_not_found` |
| No API key and the server requires one | HTTP 401 `unauthorized` |
| `--remote` names a target that is not in `remote.targets` | The command fails naming `remote.targets.<name>` |

---

[← Overlays](08-overlays.md) · [Next: GitHub and Linear Work Items →](10-github-integration.md)
