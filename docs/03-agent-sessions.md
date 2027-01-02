# Agent Sessions

An agent session is a container (on whichever [runtime](11-runtimes.md) you use) running your configured AI agent (Claude Code, Codex, OpenCode 1.x or 2.x, Cursor, Antigravity, GitHub Copilot CLI, Cline, [aw](#aw-agent-wasm), or any [custom agent](15-custom-agents.md) you define) against your project. awman handles starting the container, injecting your credentials, and connecting your terminal to the agent's input/output.

awman prepares folder trust for the repositories in each session, including
secondary repositories in a named project. Agent settings are private writable
copies, so saving trust decisions and other configuration works without changing
your host settings. Selected project skills remain read-only. Folder trust is
separate from tool approval: `--yolo`, `--auto`, and read-only mounts retain their
usual meanings.

Sessions normally use the standard stdio launch mode. You can also use
[ACP mode](#acp-launch-mode) when you want awman to render structured agent
activity instead of the agent's raw terminal stream. ACP currently supports
**Cline** and **OpenCode 1.x** (`opencode`).

---

## Freeform chat

```sh
awman chat
# or, in the TUI command box:
chat
```

`chat` launches an agent with no pre-configured prompt — a clean, blank slate. Use it for exploring the codebase, asking questions, prototyping ideas, or any task where you want to drive the conversation yourself.

In the TUI, the container window opens immediately and all keyboard input is forwarded to the agent. In command mode, the container's stdin/stdout/stderr are directly connected to your terminal.

To work on several repositories at once, open the session in a [named project](#agent-sessions-in-a-project).

**Starting in a subdirectory.** When you run `chat` or `exec prompt` from a subdirectory of a Git repository, awman asks what to mount: the repository root or only the current directory (the CLI lists `[r] Mount the Git root`, `[c] Mount the current directory only` and `[a] Abort`; type the key or its number; an empty answer or Esc aborts). If you choose the current directory, only that directory is mounted as the workspace. The repository's `.git` directory lies outside it and is not mounted, so Git does not work inside the container: the agent sees plain files with no history, status or commits. Choose the root when the agent needs Git. Ctrl-C at the question aborts the command (exit 130) instead of choosing. Non-interactive runs (piped or `--headless`) mount the root without asking. Sessions in a named project and sessions started with `--branch`, `--pr` or `--worktree` do not ask.

Press **Ctrl+C** to exit the agent session when you're done.

`awman chat`'s own exit code is the agent's exit code — a session whose agent
crashed or was killed is reported as a failure (non-zero), and the CLI, TUI
tab colour, and any API client watching the command's status all agree on
that result. This matters most for `awman chat --headless` run from a
script or CI job, where the exit code is how the caller finds out whether the
agent succeeded.

Cancelling a running chat stops the agent and waits for it to exit before the
command finishes. This also applies while an ACP agent is connecting. A
cancelled command reports a nonzero result even if the agent exits cleanly in
response to the stop request. Detaching from an existing agent is a separate
action and leaves it running.

A stop, from a cancel or from `awman agents kill`, first asks the agent to
exit and kills it if it has not after the runtime's grace period: 10 seconds
on Docker, 5 on Apple Containers and 2 on the built-in runtime. awman then
removes the container. A container that is already gone counts as stopped; a
warning that an agent "may still be running" means the runtime did not confirm
the stop. See [Stopping an agent](11-runtimes.md#stopping-an-agent) for the
time limit. A cancel that arrives while the container is still being created
repeats the stop until the launch has ended or the time limit is reached. A
container that stopped but could not be removed is reported too, because awman
cannot confirm that it is gone.

---

## ACP launch mode

ACP (Agent Client Protocol) mode gives awman a structured way to present an
agent session. Instead of showing the agent's terminal stream directly, awman
renders the agent's messages, tool activity, plans, and permission requests in
its own interface.

ACP is supported by **Cline** and **OpenCode 1.x** (`opencode acp`). `opencode-v2`
and `cursor` do not offer ACP and refuse it before launch. Other agents use the
standard stdio launch mode.

ACP is available with the Docker and Apple Containers runtimes.
The `builtin` runtime carries ACP over its own binary-clean stream: frames reach the agent byte-for-byte, and closing the client's stdin ends the agent's input as it does on Docker.

The interactive ACP experience currently ships in the **CLI**. See
[ACP in the TUI](#acp-in-the-tui) and [Workflows](#workflows-and-unsupported-agents)
below for the current limits.

### Start an ACP session

Use `--set agents.launchMode=acp` for a single session. Put the flags before the prompt
positional so they are parsed:

```sh
awman chat --agent cline --set agents.launchMode=acp
awman exec prompt --agent cline --set agents.launchMode=acp "Review the failing tests"
```

`--set` is accepted by every command. The shortest form uses your
configured agent, provided it supports ACP:

```sh
awman chat --set agents.launchMode=acp
```

To return to the normal terminal experience for one invocation, use
`--set agents.launchMode=stdio`.

---

### What changes in ACP mode

ACP changes how awman displays and drives the session. You see structured
agent responses and activity through awman's interface, rather than the
agent's raw terminal UI. Permission requests are presented by awman, and an
ACP session can continue with follow-up prompts while it remains open.

The agent still works on the current project through awman's normal isolated
agent session. ACP is a presentation and interaction choice; it does not
change which project you opened or which agent you selected.

---

### ACP in the CLI

The CLI uses an interactive stdio experience for ACP sessions: agent messages
stream to the terminal, while tool activity and other structured updates are
printed as readable blocks. When the agent asks for permission, the CLI shows
the available choices and reads your selection from standard input. After a
turn, it displays a `>` prompt for a follow-up message.

For `exec prompt`, the supplied prompt starts the first turn. For `chat`, you
can begin by entering prompts as the session runs. Press **Ctrl+D** when you
are finished entering follow-up prompts, or **Ctrl+C** to exit the session.

In a non-interactive run (`--headless`, or with `--yolo`/`--auto`), the
CLI does not prompt for follow-ups or permissions — it runs the seeded turn and
exits, matching the headless behavior of stdio agents.

---

### ACP in the TUI

Launching an ACP session in the TUI renders update summaries in the message
area. The TUI does not offer interactive follow-ups or permission dialogs for
ACP sessions; a permission request that is not pre-approved by
`--yolo`/`--auto` is denied.

ACP has no colour of its own. A window for an ACP session is coloured by
[reported status](02-using-the-tui.md#window-titles-and-colours) like any other
and carries `[ACP]` in its title, beside the isolation label.

For the interactive ACP experience today, run `awman chat --set agents.launchMode=acp`
from the CLI (outside the TUI).

---

### Selecting a launch mode

`agents.launchMode` accepts exactly two values:

```sh
awman chat --agent cline --set agents.launchMode=acp
awman chat --agent cline --set agents.launchMode=stdio
```

For persistent settings, run `awman config set agents.launchMode acp` (repo
config) or set it with `--global`. The default is `stdio`. The effective launch
mode is chosen in this order:

```
--set agents.launchMode  >  AWMAN_AGENTS_LAUNCH_MODE  >  repo agents.launchMode  >  global agents.launchMode  >  stdio
```

See [Configuration](07-configuration.md) for the config fields and the
environment variable.

---

### Workflows and unsupported agents

ACP is **not yet available for `exec workflow` steps**. If a repository sets
`agents.launchMode` to `acp` and a workflow step resolves to an ACP-capable agent, the
workflow fails before any step starts, directing you to run that agent over ACP
with `awman chat` or `awman exec prompt` instead — or to set `agents.launchMode` to `stdio`
for workflows.

With `exec workflow --dynamic`, the same check runs before the leader starts: if the
leader or any agent offered to it supports ACP, the run is refused before its worktree,
images or leader exist.

Workflow steps whose agents do **not** support ACP are governed by the global
`agents.acpFallback` setting, which defaults to `error`:

- `error` stops the workflow before any step starts and reports the step and
  agent that cannot use ACP.
- `stdio` runs those steps in the regular stdio mode and prints a warning per
  step, and the workflow proceeds.

Set the policy in your global or repo config:

```json
{ "agents": { "acpFallback": "stdio" } }
```

An explicit `--set agents.launchMode=acp` request for a single unsupported agent remains
an error, so a one-off request cannot silently change modes. See
[Workflows](05-workflows.md) for workflow setup and execution.

---

## Flags common to `chat` and other agent-launching commands

### `--agent <name>`

Override the configured agent for this session. Available agents: `claude`, `codex`, `opencode`, `opencode-v2`, `cursor`, `antigravity`, `copilot`, `cline`, [`aw`](#aw-agent-wasm), plus any [custom agent](15-custom-agents.md).

```sh
# CLI
awman chat --agent codex               # launch a Codex session for this project
awman exec workflow path/to/workflow.toml --agent cursor    # run workflow with Cursor instead of the configured agent
awman chat --agent=copilot             # --flag=value form is also accepted

# TUI command box
chat --agent cline
exec workflow path/to/workflow.toml --agent=cline
```

Both `--agent NAME` and `--agent=NAME` forms are accepted in both the CLI and the TUI command box. The TUI command box honours the flag and passes the correct agent to the container — it is not silently ignored.

This overrides the `agent` field in your repo config for this run only — no config file is modified. awman uses the agent-specific image (`awman-{project}-{agent}:latest`) for the session.

If the agent image does not yet exist, awman builds the project base image (if needed) and the agent image before launching.

Interactive Codex sessions run as `codex --no-daemon`: recent Codex releases otherwise try to start a background server that the container doesn't have, and exit with `daemon executable not found`. If an older Codex image rejects the flag, rebuild it with `awman ready --build --no-cache` (without `--no-cache`, Docker reuses the cached layer holding the old Codex). Non-interactive runs (`codex exec`) don't get the flag, because they reject it. An `agents.flags` entry for `--no-daemon` is redundant: awman drops it from interactive launches and warns that non-interactive runs may reject it.

Passing an unknown agent name exits immediately with a list of valid options:

```
error: unknown agent 'foo'; first-party: claude, codex, opencode, opencode-v2, cursor, copilot, cline, antigravity, aw; custom: (none); define one with: awman new agent foo
```

### `--model <NAME>`

Override the model used by the launched agent for this session.

```sh
# CLI
awman chat --model claude-opus-4-6
awman exec workflow path/to/workflow.toml --model claude-haiku-4-5
awman chat --model=gpt-4o               # --flag=value form is also accepted

# TUI command box
chat --model claude-opus-4-6
exec workflow path/to/workflow.toml --model=claude-haiku-4-5
```

Both `--model NAME` and `--model=NAME` forms are accepted in both the CLI and the TUI command box.

The model name is passed verbatim to the agent's own model flag — awman does not validate the value. If the name is not recognised by the agent, the agent surfaces its own error. This means any model the agent supports can be used without awman needing updates when providers release new models.

Per-agent translation and expected `<NAME>` format:

| Agent | Flag appended | Expected format |
|-------|--------------|-----------------|
| `claude` | `--model <NAME>` | bare model ID (e.g. `claude-opus-4-6`) |
| `codex` | `--model <NAME>` | bare model ID (e.g. `gpt-4o`) |
| `antigravity` | `--model <NAME>` | model slug from `agy models` |
| `opencode` | `--model <NAME>` | **`provider/model` required** (e.g. `anthropic/claude-3-5-sonnet`) |
| `opencode-v2` | `--model <NAME>` | `provider/model`, as for `opencode`. Interactive sessions with `--model` use OpenCode 2.x's minimal interface (`opencode mini`); see [OpenCode 1.x and 2.x](#opencode-1x-and-2x) |
| `cursor` | `--model <NAME>` | model name as listed by `cursor-agent models` |
| `cline` | `--model <NAME>` | model ID for the selected provider; use `--agent-flag --provider` to select a provider for one run |
| `copilot` | `--model <NAME>` | bare model ID |
| `aw` | `--model <NAME>` | model ID for the manifest's model hook |

For agents that support multiple providers (`opencode`, for example), the `provider/model` slash form lets you target a specific provider when more than one is configured. awman passes the value through verbatim — the agent does the routing.

An agent with no model flag (a custom agent whose definition declares none) refuses `--model` with `agent '<name>' does not support a model flag`.

`--model` can be combined freely with `--agent`, `--yolo`, `--auto`, and all other flags. When used with `exec workflow`, the flag value acts as the default model for every workflow step that does not define its own `model` field. See [Per-step model overrides](05-workflows.md#per-step-model-overrides).

### `--headless` / `-n`

Run the agent in print/batch mode — no interactivity required. The agent executes, produces output, and exits. `-n` is a short alias for `--headless` and works on every command that has the flag (`chat`, `exec prompt`, `exec workflow`, `ready`, `edit`, `new spec`, `new skill`). It also makes awman's own prompts take their non-interactive answer instead of asking, even on a terminal; `--json` implies it.

| Agent | Flag used |
|-------|-----------|
| Claude | `--print` |
| Codex | `exec` subcommand |
| OpenCode 1.x | `run` subcommand |
| OpenCode 2.x | `run` subcommand, prompt on stdin |
| Cursor | `--print --trust` (text output, or `stream-json` for structured and API runs) |
| Antigravity | `--print` |
| Copilot | `-p <prompt>` |
| Cline | positional prompt (one-shot) |
| aw | `-p <prompt>` (text output) |

Useful for CI pipelines, scripting, or when you want the output captured rather than live.

### `--interactive`

`exec prompt` and `exec workflow` accept `--interactive` to request a PTY and
live terminal interaction. It conflicts with `--headless`. In a local CLI run
where interactive mode is already the default, it makes no change. The remote
`exec` commands forward this flag to the server.

Daemon-managed runs have feature-specific defaults. Squad runs are always
interactive: each runs in a terminal-sized PTY that you can watch from its
[task tab](12-squad.md#squad-in-the-tui), and there is no setting to change that
(a leftover `daemon.features.squad.interaction` or `allowOverride` value in your
config is ignored with a warning). Pushed worker jobs use
`daemon.features.worker.push.interaction` (`headless` by default), and the
worker's `allowOverride` (default `true`) controls whether an individual run can
choose the other mode. The configuration also accepts
`daemon.features.worker.pull.interaction`, but awman does not currently run
pulled jobs. See [Configuration](07-configuration.md#daemon-terminal-size-and-interaction).

### `--overlay <SPEC>`

Mount additional host resources into the agent container. Accepts typed overlay expressions:

- `dir(host_path:container_path[:ro|rw])` — mount a host directory (permission defaults to `:ro`)
- `env(VAR)` — pass a host environment variable into the container
- `skill(name)` / `skill(*)` — mount a named skill, pulled library, or all hand-authored global skills
- `ssh()` — mount `~/.ssh` read-only (for Git operations over SSH)

May be repeated or comma-separated. Available on `chat`, `exec prompt`, and `exec workflow`.

```sh
awman chat --overlay "env(ANTHROPIC_API_KEY)"
awman chat --overlay "ssh()"
awman chat --overlay "dir(/data/reference:/mnt/reference:ro)"
awman exec workflow path/to/workflow.toml --overlay "env(GITHUB_TOKEN),ssh(),skill(*)"
```

See [Overlays](08-overlays.md) for the full reference including config-based overlays, the `AWMAN_OVERLAYS` env var, and conflict resolution rules.
See [Security & Isolation](04-security-and-isolation.md#overlay-mounts) for security considerations.

### `--agent-flag <ARG>`

Append an extra argument to the agent's command for this run. Repeat it for multiple arguments; they are appended in order, after awman's own flags and before the initial prompt. Available on `chat`, `exec prompt`, and `exec workflow`. `remote exec` forwards it to the remote host, where it replaces that host's `agents.flags` entry for the run.

A value may start with `-`: both `--agent-flag --effort` and `--agent-flag=--effort` preserve it as one provider argument. Repeat the flag to pass the value as a separate token:

```sh
awman chat --agent codex --agent-flag=--search
awman exec prompt --agent-flag=--config --agent-flag=key=value "fix the build"
```

`--agent-flag` replaces the [`agents.flags`](07-configuration.md#pass-extra-flags-to-an-agent) config entry for the agent the command launches; it does not add to it. In `exec workflow` it applies to the workflow's default agent (the workflow's `agent` field, else `--agent`, else config); steps that name a different agent keep that agent's configured `agents.flags`. With `--dynamic`, it also reaches the leader when the leader's agent is the selected one (`--agent`, else config).

### Host Docker access: `--overlay 'docker()'`

`--overlay 'docker()'` (quote it) mounts the host Docker socket into the container, giving the agent the ability to build and run Docker containers. It replaces the removed `--allow-docker` flag, which now stops with a message pointing here. Granting it prints a warning: the agent can then modify files outside its workspace, including other worktrees' Git metadata. See [Security & Isolation](04-security-and-isolation.md#docker-socket-access) for details on when to use this.

### Installing your own `node_modules`

A `node_modules` built on your Mac contains binaries for macOS, which a Linux container cannot run (and the reverse). [Workspace exclusions](07-configuration.md#workspace-exclusions) let the agent install its own copy inside the container while your host copy stays untouched. The steps are the same on Mac and Linux:

```sh
# 1. Save the rule for this repository
awman config set workspace.excludedDirs app/node_modules

# 2. Start a session and ask the agent to install and test
awman chat
#   > cd app && npm ci && npm test
```

Inside the session, `app/node_modules` starts empty, so `npm ci` fills a container-private copy and `npm test` uses it. When the container exits the copy is discarded; the next session starts empty again. Edits to `package.json` and the lockfile are ordinary workspace edits and do appear on your host. With `--read-only-workspace` the excluded directory is empty and read-only, so the agent cannot install into it; an install from an earlier session is never carried over. Run the install and the tests in one writable session.

This needs a runtime that can enforce the exclusion; in this release none is yet qualified, and the launch is refused with a message naming the runtime and reason (see [Workspace exclusions by runtime](11-runtimes.md#workspace-exclusions-by-runtime)). In a workflow, run install and tests in the same step ([details](05-workflows.md#workspace-exclusions-and-containers)).

### `--read-only-workspace`

Use `--read-only-workspace` (on `chat`, `exec prompt` or `exec workflow`) when you want an agent to inspect a
checkout without changing it. This is useful for running several planning or
review prompts concurrently against the same checkout: each agent can read the
same files, while its workspace mount prevents it from creating, changing, or
deleting repository files.

```sh
awman exec prompt --read-only-workspace "Review the authentication flow for security issues"
awman exec prompt --read-only-workspace "Suggest a test plan for the current changes"
```

The workspace mount is read-only, while these locations remain writable:

- `/awman/output`, when the run has a persistent output directory mounted.
- Context directories mounted read-write for the run. In a [named project](#planning-read-only-runs-and-worktrees), project and repository contexts are read-only too.
- `/tmp`, which is a temporary filesystem discarded when the run ends.
- The agent's home directory, used for its own settings and cache files.

The agent receives a prompt section explaining the available writable
locations. A runtime that cannot enforce a read-only workspace rejects the
command during preflight; awman never retries it with a writable workspace.
The `--read-only-workspace` option is allowed for both `exec prompt` and
`exec workflow` API commands. API clients can check whether the server's
runtime supports it by looking for `read_only_workspace` in the `capabilities`
array returned by `GET /v1/status`; the capability is absent when the runtime
cannot enforce a read-only workspace.
It cannot be combined with `docker()` (from any source), since access to the host Docker daemon
could bypass the workspace mount. Overlays exposing a runtime control socket
or its protected parent directories are also refused, including paths reached
through symlinks. See [API & Remote Mode](09-api-and-remote-mode.md#get-v1status)
for the status response details.

For workflows, set `read_only_workspace = true` on individual review or
planning steps when only those steps should be read-only. Other steps retain
their normal workspace access:

```toml
[[step]]
name = "implement"
prompt = "Implement the planned changes."

[[step]]
name = "review"
depends_on = ["implement"]
prompt = "Review the implementation for correctness and style."
read_only_workspace = true
```

The command-level `exec workflow --read-only-workspace` applies to every agent
step. Individual step settings can only make a step read-only; they cannot
make it writable when the command flag is set. Use per-step settings for a
workflow containing setup or teardown actions, since those actions are not
agent steps and remain writable. The command-level option cannot be combined
with `--dynamic`.

### `--branch`, `--pr` and `--worktree`

`chat` and `exec prompt` normally run in your current checkout. Three mutually exclusive flags run the session in a separate Git worktree instead, so the agent works on a branch without touching your checkout. They are available on the CLI and in the TUI, not through the HTTP API.

```sh
awman chat --branch feature/login
awman exec prompt --pr 482 "Fix the failing test"
awman chat --worktree pr-482
```

Put awman flags before the prompt text. `awman exec prompt "Fix the failing test" --pr 482` fails with an ordering hint before launch. This applies to known options, short aliases and clusters, and `--name=value` forms, including global options such as `--set`. Prose within one argument, such as `"Explain --model and --headless"`, stays literal. To pass standalone flag-looking tokens as prompt text, put `--` before the first prompt token: `awman exec prompt -- --model`. A `--` after prompt text has started is itself prompt text and does not disable this check.

`exec prompt` requires a nonblank task or `--work-item`, in both interactive and headless modes. Missing task input exits with usage code 2 before image preparation or launch. Provider failures retain their nonzero exit codes; runtime wait failures also fail the command.

Before launch awman prints the worktree path and branch. The session's container mounts that worktree (see [Security & Isolation](04-security-and-isolation.md#session-worktrees)).

**`--branch <name>`** runs in a worktree for that branch. What happens depends on where the branch exists:

| On `origin` | Local | Result |
|---|---|---|
| Yes | No | The branch is fetched and a worktree is created with a local branch tracking it |
| Yes | Yes | The local branch is fast-forwarded to `origin` when it can be, then used. If it has local commits that `origin` lacks, awman warns and keeps them |
| No | Yes | The existing local branch is used as it is |
| No | No | A new branch is created from the `HEAD` of the checkout you ran the command in. Uncommitted changes there are not carried over, and awman says so |

If there is no `origin` remote, awman warns and treats the branch as absent from the remote. A network or authentication failure while checking `origin` stops the command rather than quietly creating a new branch. awman never waits for a password or SSH prompt: SSH runs in batch mode (unless you set `GIT_SSH_COMMAND`, `GIT_SSH` or a global `core.sshCommand`), so connect to a new SSH host once outside awman to accept its host key, and use an SSH agent for keys with a passphrase. A remote that does not answer within five minutes is reported as an error. A remote-only branch in a single-branch clone gets a fetch mapping for that branch added to the remote, so its upstream works.

**`--pr <number|URL|owner/repo#N>`** runs in a worktree for a GitHub pull request. For a pull request from the same repository, the worktree uses the PR's head branch just like `--branch`. A pull request from a fork, or whose head branch was deleted, gets a suggested local branch such as `awman/pr-482-fix-login-timeout`, created from GitHub's pull ref; pushes from it do not update the PR. A closed or merged PR still works, with a warning. See [GitHub Integration](10-github-integration.md#pull-requests-for---pr) for accepted formats, authentication and fork details.

**`--worktree <name|path>`** reuses a worktree that already exists. A bare name is the exact folder name inside this repository's directory under `~/.awman/worktrees/`; no other spelling is tried (a number is not zero-padded, and there is no search by branch or work item). A value containing a path separator or starting with `.` is a path, and a relative path is resolved from the directory you ran the command in. The worktree must belong to this repository. Nothing is fetched, checked out or merged, and a worktree with a detached HEAD runs with a warning. If the name isn't found, the error lists the directories searched and the worktrees available.

Worktrees created by `--branch` and `--pr` live under `~/.awman/worktrees/<repo-name>-<hash>/`. The parent folder keeps its hash so two checkouts with the same name never collide; the folder inside it is the branch's readable form, with each `/` and any other character outside letters, digits, `.`, `_` and `-` replaced by your [part separator](07-configuration.md#branch-and-worktree-names) (`-` by default). `--branch feature/login` is checked out in `feature-login`, and `--branch connor/ENG-123-fix` in `connor-ENG-123-fix`. awman prints the path and branch before launch and when the session ends, so you can reopen one with `--worktree feature-login`, the full path, or `--branch feature/login`.

**Names are suggested, and you can edit them.** In the TUI and an interactive CLI, `chat` and `exec prompt` show a **Branch and worktree names** review before awman fetches, creates or builds anything: Enter accepts the names as shown, **n** opens the [names editor](05-workflows.md#branch-and-worktree-names), and Esc cancels. A branch you gave with `--branch` and a pull request's own head branch are used exactly as given and are not editable; the worktree folder can be edited, and a generated name (a fork pull request's `awman/pr-<N>-<title>` branch, or a new branch in a named project's other repositories) can be edited too. A name that is already taken is warned about and offered with a numeric suffix; awman never reuses or overwrites an existing branch or folder. With `--headless` or `--json`, no review is shown and the next free name is used.

**Work created by earlier versions.** Branches and worktrees created under earlier naming (such as `br-<branch>-<hash>` or `pr-<N>` folders) are left as they are and are not found, migrated or resumed automatically. Open them with `--branch <branch>` (when the branch exists) or `--worktree <name-or-path>`, using the folder name shown by `git worktree list`.

Details that apply to all three:

- **Worktrees are kept.** awman never merges, discards or deletes these worktrees, and there is no prompt afterwards. When the session ends it prints `Worktree kept at <path> (<branch>).` Remove one yourself with `git worktree remove`.
- **Already checked out is reused.** If the branch is already checked out in another worktree of this repository, awman uses that one. awman records privately that this launch is using it, so a launch that created it and then failed never removes it; if that record cannot be written, the launch is refused. If it is checked out in your main checkout, the command stops and tells you to switch that checkout to another branch or run without the flag.
- **Reused worktrees are refreshed carefully.** awman fast-forwards a reused worktree only if it is clean and strictly behind its remote; one with uncommitted changes, local commits or diverged history is left as it is, with a warning. Edits inside a submodule do not count as changes; awman warns that it [did not check there](04-security-and-isolation.md#submodules-and-nested-repositories). This also applies when another session is already running in that worktree: if its tree is clean and behind, the second launch fast-forwards it underneath the first. Use `--worktree <name>` for the second session if you want to join it without any fetch or fast-forward.
- **A taken name is never overwritten.** If the suggested folder or branch is already used by something else, awman warns and offers the next free name with a numeric suffix (`feature-login-2`) instead; it never reuses, resets or removes the other branch or folder. A stale worktree registration still stops the command; run `git worktree prune` yourself after inspecting it.
- **Your checkout's configuration applies.** Agent, trust, repo config and overlays come from the checkout you ran the command in, not from the worktree. See [Security & Isolation](04-security-and-isolation.md#session-worktrees).
- The repository must have at least one commit.

`exec workflow` also has a `--worktree` flag, but there it is a switch that creates and manages a workflow worktree, implied by `--yolo` and `--auto`, with a merge-back prompt at the end; see [Workflows](05-workflows.md#worktrees).

---

## Permission modes

Every agent-launching command (`chat`, `exec prompt`, `exec workflow`, and their `remote` equivalents) runs at one of four permission levels. They differ only in how much the agent may do without asking you first:

| Level | Flag | The agent… |
|-------|------|-----------|
| **Ask** (default) | *(none)* | Prompts before every file edit and shell command |
| **Plan** | `--plan` | Starts in the agent's native plan or read-only mode; the workspace stays writable unless you add `--read-only-workspace` |
| **Auto** | `--auto` | Auto-approves file edits and writes; still prompts before shell commands and other high-risk operations |
| **Yolo** | `--yolo` | Skips every permission prompt and never pauses for confirmation |

When both `--yolo` and `--auto` are passed, `--yolo` wins. `--plan` together with an explicit `--yolo` or `--auto` is refused (`plan and yolo modes are mutually exclusive`).

Not every agent implements every level. `--plan` on a custom agent with no native plan delivery is refused before launch, so a plan request never silently runs at the agent's default level. For `--auto` and `--yolo`, a mode you pass yourself that the agent has no equivalent for is refused before launch, naming the alternative. A mode that only comes from a default (for example the API and worker `--yolo` default) is not applied: the session launches at the agent's own default permission level and awman shows a warning saying so. Check the tables below before relying on a mode.

### `--plan`

Start the agent in its native planning or read-only mode. `--plan` selects only the
agent's **starting mode**: it adds the agent's own plan selector and nothing else.
It does not make the workspace read-only (see [`--read-only-workspace`](#--read-only-workspace))
and awman does not lock the mode — the agent's own mode switch still works, so you
can plan and then move to implementation in the same container and conversation.

Every built-in agent except [`aw`](#aw-agent-wasm) supports `--plan`:

| Agent | Interactive | Headless (`--headless`) | Starting mode |
|-------|-------------|-------------------------|---------------|
| `claude` | `--permission-mode plan` | same | Claude plan mode |
| `codex` | `--sandbox read-only` | `codex exec --sandbox read-only` | Read-only sandbox (Codex has no separate plan mode) |
| `opencode` | `--agent plan` | `run --agent plan` | OpenCode's `plan` agent |
| `opencode-v2` | private settings set `default_agent` to `plan` | `run --agent plan` | OpenCode's `plan` agent |
| `cursor` | `--mode plan` | `--print --trust … --mode plan` | Cursor plan mode |
| `copilot` | `--plan` | `--plan … -p <prompt>` | Copilot plan mode |
| `cline` | `--tui --plan` | `--plan` | Cline plan mode |
| `antigravity` | `--mode plan` | `--print --mode plan` | Antigravity plan mode |

Things to know:

- `--plan` conflicts with an explicit `--auto` or `--yolo` (usage error, exit 2). A
  yolo or auto level that comes only from configuration or an API default is not
  applied to a `--plan` launch, and awman prints a notice saying so.
- awman refuses, before building an image or starting a container, a launch whose
  `--agent-flag` values, `agents.flags` entry or mounted provider settings select a
  different mode than the one `--plan` asks for (`agent_mode_conflict`). For OpenCode, an
  `OPENCODE_PERMISSION` variable is not passed to a `--plan` launch (a warning says so);
  a config that redefines or disables the `plan` agent is refused. A symlinked
  `~/.config/opencode/opencode.json` cannot be verified and is refused.
- An agent or route that cannot deliver its starting mode is refused with
  `native_capability_unavailable` (HTTP 409) rather than launching with write
  permissions. This covers custom agents without a plan delivery, ACP launches
  for agents that cannot select a mode. On `opencode-v2`, `--plan` combined with
  `--model` in an interactive session is refused (that interface has no plan mode).
- Copilot's one-shot prompt flag moved to directly before the prompt, so headless
  Copilot now runs `copilot --yolo -p <prompt>` rather than `copilot -p --yolo <prompt>`.
- Codex's `--sandbox read-only` is a Codex sandbox, not an awman mount. Escalating
  from it inside the session uses Codex's own permission controls.
- Matching selectors you also pass yourself (for example
  `--agent-flag=--permission-mode=plan`) are de-duplicated; `--plan` combined with
  `--headless` and `--read-only-workspace` is allowed.

### Plan mode and read-only workspace are independent

`--plan` and `--read-only-workspace` answer different questions and can be combined
freely. Neither one implies the other.

| Flags | Agent starts in | Workspace mount |
|-------|-----------------|-----------------|
| neither | its normal mode | read-write |
| `--plan` | its plan mode | read-write — the agent can still be switched to implement in the same container |
| `--read-only-workspace` | its normal mode (including any configured `--auto`/`--yolo`) | read-only |
| `--plan --read-only-workspace` | its plan mode | read-only |

```sh
awman chat --plan                                      # plan first, then switch to implementing
awman exec prompt --plan "Outline the migration"        # plan mode, workspace still writable
awman exec prompt --read-only-workspace "Review auth"   # normal mode, files cannot change
awman exec prompt --plan --read-only-workspace "Plan"   # both guarantees
```

The guarantees are separate. `--plan` is the agent's own behavior and is only as
strong as that agent enforces it. `--read-only-workspace` is enforced by the
runtime mount, whatever the agent does. Use `--read-only-workspace` when files
must not change, and `--plan` when you want the agent to start by planning.
Switching from plan mode to implementation inside the same session (for
example with Claude's or Cursor's mode toggle) needs no awman involvement and
keeps one container and one conversation; with `--read-only-workspace` it can
plan and discuss but cannot write the repository.

`chat` accepts `--read-only-workspace` as well as `exec prompt` and `exec workflow`.

### `--auto`

Enable the agent's intermediate automatic approval mode. The exact permissions vary by CLI: OpenCode approves actions that are not explicitly denied, Cline approves all tools with this flag, and Codex runs writes and commands inside its workspace sandbox without asking and prompts only to escalate beyond it.

| Agent | `--auto` flag |
|-------|--------------|
| `claude` | `--permission-mode auto` |
| `codex` | `--sandbox workspace-write --config approval_policy="on-request"` |
| `opencode` | `--auto` |
| `opencode-v2` | *(no equivalent — explicit `--auto` refused; a default is not applied, with a warning)* |
| `cursor` | *(no equivalent — explicit `--auto` refused; a default is not applied, with a warning)* |
| `antigravity` | `--mode accept-edits` |
| `copilot` | *(no equivalent — explicit `--auto` refused; a default is not applied, with a warning)* |
| `cline` | `--auto-approve true` |
| `aw` | *(no equivalent — explicit `--auto` refused; a default is not applied, with a warning)* |

Combined with `exec workflow`, `--auto` implies `--worktree`, but it does **not** auto-advance stuck steps — that countdown is `--yolo`-only.

### `--yolo`

Unattended workflow operation. awman applies the agent's permission bypass flag where one exists and advances workflow steps without waiting for approval.

```sh
awman exec workflow aspec/workflows/implement-feature.toml --yolo
awman chat --yolo
```

Yolo mode is a good fit when you have a well-specified work item you trust the agent to implement, when you want a multi-step workflow to run end-to-end without manual advancement, or when you have already reviewed the approach in a `--plan` session. It is a poor fit for work that will hit decisions genuinely needing your input, for open-ended `chat` sessions, and for anything difficult to undo.

`--yolo` does three things:

**1. Requests the agent's permission bypass mode where supported.** The agent-specific flag is appended to the container entrypoint before launch:

| Agent | Flag appended |
|-------|--------------|
| `claude` | `--dangerously-skip-permissions` |
| `codex` | `--dangerously-bypass-approvals-and-sandbox` |
| `opencode` | *(no equivalent — explicit `--yolo` refused; a default is not applied, with a warning)* |
| `opencode-v2` | `--auto` |
| `cursor` | `--force` |
| `antigravity` | `--dangerously-skip-permissions` |
| `copilot` | `--yolo` (allow all permissions) |
| `cline` | `--yolo` |
| `aw` | `--approval allow-all` (see [aw permission modes](#aw-permission-modes)) |

An implied `--yolo` (the HTTP API default, `--dynamic` and Squad runs) has the same effect as one you pass yourself, for every agent. The one difference is a mode the launch cannot deliver: when you passed it, the launch is refused; when it is only implied, awman leaves it out and warns.

**2. Implies `--worktree` for workflow execution.** Running a workflow with `--yolo` automatically creates an isolated Git worktree, and prints:

```
--yolo implies --worktree. Running in isolated worktree.
```

Passing `--worktree` as well is accepted — no duplicate worktree is created. This applies to `exec workflow` only: on `chat` and `exec prompt`, `--yolo` does not create a worktree. Use `--branch`, `--pr` or `--worktree <name>` there if you want isolation (see [`--branch`, `--pr` and `--worktree`](#--branch---pr-and---worktree)).

**3. Auto-advances stuck workflow steps.** When a step goes silent, a countdown advances the workflow for you. See [Auto-advance when stuck](05-workflows.md#auto-advance-when-stuck-yolo-mode) in the workflow guide for the countdown, how it appears in each frontend, and how to cancel it.

### Disallowed tools

`agents.yolo.disallowedTools` lists tools the agent may not use while `--yolo` is on. Set it in per-repo or global config (a repo list replaces the global one; lists are not merged):

```json
{
  "agents": { "yolo": { "disallowedTools": ["Bash", "computer"] } }
}
```

Every `--yolo` launch — `chat`, `exec prompt`, each `exec workflow` step, and API commands, which default to `--yolo` — passes the list to the agent. Without `--yolo` the list is ignored.

| Agent | How the list is applied |
|-------|-------------------------|
| `claude` | `--disallowedTools Bash,computer` |
| every other agent | No disallowed-tools mechanism: the `--yolo` launch is refused |

A tool restriction is never dropped silently. When the agent cannot enforce the list, awman refuses to start it:

```
invalid configuration: agents.yolo.disallowedTools (Bash, computer) is set, but agent 'codex' has no way to enforce a disallowed-tools list here, so awman refuses to launch it with --yolo. ...
```

To run such an agent with `--yolo` in one repo, clear the list there with `awman config set agents.yolo.disallowedTools ""` (an empty repo list replaces the global one), or run without `--yolo`. A custom agent applies the list when its definition declares a disallowed-tools flag.

### Yolo through the HTTP API

Commands submitted through the API (`POST /v1/worker/commands`) run with `--yolo` applied **by default** for `chat`, `exec prompt`, and `exec workflow` — the server assumes unattended execution unless your request specifies the flag itself. Pass `--yolo=false` to run without it. Jobs that a worker [pulls from a work server](17-workers-and-work-servers.md) never rely on this default: the job's `exec.yolo` decides, and the worker always passes `--yolo` or `--yolo=false`. The response's `flags_applied` field confirms which defaults were used; see [Submit a command](09-api-and-remote-mode.md#submit-a-command).

### Security considerations

- `--yolo` removes the human checkpoints that catch unintended agent actions. Only use it with agents and work items you trust.
- `exec workflow --yolo` is the recommended autonomous pattern: isolated branch, structured phases, auto-advancing, easy to discard if the output isn't right.
- Cursor's `--force` (what `--yolo` passes) runs commands unless Cursor explicitly denies them. awman passes `--force` only for `--yolo`; headless runs also pass `--trust` (workspace trust), which is a separate flag.
- Copilot supports `--yolo` only — `--auto` has no equivalent and is refused when you pass it.
- Cline's `--auto` enables tool auto-approval; its `--yolo` skips confirmations and exits after the turn.

---

## Custom agents

Any CLI coding agent that awman does not ship with can be added as a **custom agent**: a small TOML definition in `.awman/agents/` (this repo) or `~/.awman/agents/` (all repos). Once defined and approved, it works with `--agent`, `awman config set agent`, and workflow steps like a built-in agent. Capabilities such as plan, auto and yolo modes, `--model`, and non-interactive mode come from the flags in the definition, and a mode the definition does not declare is refused when you pass it yourself (a defaulted one is not applied, with a warning). See [Custom Agents](15-custom-agents.md) for the full guide, including `awman new agent`.

---

## Agent sessions in a project

A tab in a named [project](01-concepts.md#projects) runs `chat`, `exec prompt` and `exec workflow` with all the project's repositories. Open one from the [TUI](02-using-the-tui.md#tabs-in-a-project). Commands you run from your shell, such as `awman chat`, use the Default project unless you pass `--project`. Default sessions work as described in the rest of this guide, with the repository at `/workspace`.

### What is mounted

| Container path | Contents | Present |
|---|---|---|
| `/workspace/repos/<slug>` | One mount for each repository in the project | Always, even for a one-repository project |
| `/awman/project` | The project folder, [editable setup](07-configuration.md#editing-setup-with-an-agent) | Project-owned setup |
| `/awman/context/project`, `/awman/context/repo`, `/awman/context/repos/<slug>` | [Context directories](08-overlays.md#contextproject-and-repository-context-in-a-project) | When requested with `context()` |

The agent starts in `/workspace/repos/<slug>` for the primary repository, or in the subdirectory you chose for the tab. Only the repositories themselves are mounted, never a directory that contains them. A linked worktree's shared Git directory is mounted as well, so Git works in it. If any repository is missing or unreadable, the launch fails; awman does not start with only some of them.

### Skills in a project

A named-project session takes its skills from **one** setup source:

- **Project-owned setup:** `<project>/.awman/skills/`.
- **Primary-repository setup:** one folder of the tab's primary repository, chosen as below.

A skill is a folder holding a `SKILL.md`. Selected setup skills are delivered automatically. If the folder is missing, empty or holds only other files, the project contributes no skills and awman mounts nothing for it; add `<name>/SKILL.md` and the next launch delivers it. awman does not create `.awman/skills/` when you create or prepare a project or launch an agent. [Creating a skill](#creating-skills) makes it when it is first needed. Global and library skills are added only when you ask with [`skill()` overlays](08-overlays.md#skillname). Choosing a different primary repository for a tab also changes where its setup skills come from. awman never selects a sibling repository's skills, even when the primary has none.

Skill delivery problems that awman can identify from the request and agent
definition are refused before image preparation. A custom agent without
`settings.skills_dir` cannot receive an explicit `skill(...)` request; awman
reports an error like this:

```
skill_delivery_unsupported: agent 'pi' cannot receive skill(guide): its definition sets no settings.skills_dir. Remove the overlay, or set settings.skills_dir in the agent definition.
```

The requested names are listed in request order. In a named project,
`skill(*)` also gets this refusal when it resolves skills that must be
delivered and the agent has no skills directory.

In a named project, skills are read-only while settings are writable. If the
delivered skills directory is equal to or above the settings directory, its
mount would hide the writable settings and awman refuses before preparing an
image. For example, the refusal for a skills directory at `~/.pi` and settings
at `~/.pi/agent` says:

```
skill_destination_conflict: agent 'pi' delivers skills to ~/.pi (settings.skills_dir), which contains its settings directory ~/.pi/agent (settings.host_dir); read-only skills would hide the writable settings. Set settings.skills_dir to a separate directory, or to one nested inside the settings directory (for example ".pi/agent/skills").
```

Put skills in a separate directory or nest `skills_dir` under `host_dir`, such
as `.pi/agent/skills`. With no skills to deliver, awman makes no skills mount
and this destination check does not apply.

#### Which repository folder is used

With primary-repository setup, awman checks these folders, in order, and uses the first one that exists:

1. The folder named by the [`skills.setupDir`](07-configuration.md#project-skills) setting, if set.
2. The folders the launched agent scans for skills (the table below, or a custom agent's [`repo_skill_discovery`](15-custom-agents.md#settings)), in order.
3. `.agents/skills`.

| Agent | Folders it scans, in order |
|---|---|
| `claude` | `.claude/skills` |
| `codex` | `.codex/skills`, `.agents/skills` |
| `opencode`, `opencode-v2` | `.opencode/skill`, `.opencode/skills`, `.claude/skills`, `.agents/skills` |
| `cursor` | `.cursor/skills`, `.claude/skills`, `.agents/skills` |
| `copilot` | `.github/skills`, `.claude/skills`, `.agents/skills`, `.copilot/skills` |
| `cline` | `.cline/skills`, `.clinerules/skills`, `.claude/skills`, `.agents/skills` |
| `antigravity` | `.agent/skills`, `.agents/skills`, `.gemini/skills` |

The choice is made for each launched agent, so two agents in one project can use different folders. To make them all use the same one, set it:

```sh
awman config set skills.setupDir .agents/skills --project Payments
```

The first folder that exists is selected, even if it is empty: awman does not move on to a later one. Skills in the other folders are not delivered, and their presence alone produces no warning. A folder that is a symlink (or is reached through one) is never followed: awman says so and tries the next. It also tells you when the folder named by `skills.setupDir` does not exist. If there is no skill folder at all, the session has no setup skills.

**Queued project jobs.** If the selected setup skill folder exists, awman refuses to queue the job. If it appears while the job is waiting, awman refuses to start it. A folder the agent can discover elsewhere in a repository never causes a refusal.

#### Repository folders stay visible

When delivering skills for a launch, awman leaves repository skill folders visible and unchanged. Each repository is mounted as it is, so an agent may discover skills there by itself, including in sibling repositories and in folders between a repository root and the working directory. awman cannot control which copy an agent prefers. When a skill awman delivers has the same name as one in such a folder, awman [reports the overlap](#skill-collisions-and-warnings) and starts the agent. A repository folder on its own, with no shared name, is not reported. Authoring commands such as `new skill` still create files in the selected setup folder.

Built-in agents cannot use ACP in a named project. [Custom agents](#which-agents-work-in-a-project) can use it when their definition supports the required directory and project-description delivery.

Agent settings are copied into private session directories. Changes in a session
do not modify your host settings. Awman copies supported configuration and
customizations, leaving out unrelated host history, caches, databases and daemon
sockets, including files introduced by newer agent versions.

Private settings use the session's temporary directory. Symlinked temporary
directory paths, including macOS's `/var` path, are supported; selected settings
files and directories must still pass the safety checks below.

| Agent | Host settings included |
|---|---|
| aw | `manifests/` and `plugins/` from `~/.aw`, or from `~/.config/aw` when `~/.aw` does not exist. |
| Claude | Settings JSON, instructions, rules, commands, agents, hooks, plugins, output styles and skills; the separate Claude config is sanitized and credentials are supplied separately. |
| Codex | Config and config profiles, managed policy, auth file, instructions, rules, prompts, agents, hooks, plugins and skills. |
| OpenCode 1 | Config and TUI JSON/JSONC, instructions, agents, commands, plugins, tools, themes, skills and the separate auth file. |
| OpenCode 2 | The same configuration selection; host auth and history databases are not copied. |
| Cursor | No host settings or credentials; starts with private storage and explicitly granted authentication. |
| Copilot | Config/settings, instructions, MCP/LSP definitions, agents, hooks, extensions, installed plugins, skills and MCP credential files. |
| Cline | Global state, secrets and the settings directory under `~/.cline/data`. |
| Antigravity | Settings, the first-run setup record (`antigravity-cli/cache/onboarding.json` only), instructions, CLI rules/agents/hooks/plugins/skills and credentials supplied separately. |

The selection is explicit: other files in these directories are not copied.
Keep custom helper files within the supported customization directories, or
provide them with an explicit directory overlay. Unsafe or oversized selected
configuration fails the launch with the affected settings path; awman does not
drop that configuration or fall back to mounting the live host directory.
Each agent's settings directory is copied up to a limit of **128 MiB and
5,000 files and folders** by default. A directory over the limit is never
partly copied; see [When host settings are too large](#when-host-settings-are-too-large).
Secure host-settings copying currently requires Unix. On Windows, an existing
host settings directory is refused; missing settings start empty. Cursor's
no-host-seed behavior is unchanged.

Named projects replace native host skills with the project's resolved skill set,
including when that set is empty. Default sessions retain native skills.
Explicitly selected settings profiles retain their own supported history; it is
not copied again through the settings size limit when adding project skills.


awman tells the agent, in its system prompt, the project's name, each repository's path and whether it is writable, the current directory, the setup source and, with project-owned setup, which setup files it can edit. Your context and workflow instructions follow.

### Which agents work in a project

An agent must be able to receive that description. It must also be able to open extra directories whenever there is more than the one it starts in: a second repository, project-owned setup, or a tab started in a subdirectory.

| Agent | In a named project |
|---|---|
| `claude`, `codex`, `copilot` | Supported |
| `aw` | Supported; a manifest hook must grant `{add-dir}` |
| `cline`, `antigravity` | Only with one repository, primary-repository setup, and the tab at the repository root |
| `opencode`, `opencode-v2`, `cursor` | Not supported |
| [Custom agents](15-custom-agents.md) | Depends on the definition, below |

A custom agent works in a named project by default. Nothing needs declaring: awman mounts every repository, starts the agent in the right directory and tells it about the project. Only `projects = false` opts out, and a definition can say how its CLI is told about the extra directories:

```toml
[workspace]
projects = true              # the default; false refuses every named-project launch
additional_dirs = "flag"
additional_dirs_flag = "--add-dir"
```

`additional_dirs` is `flag` (awman repeats the long flag once for each directory), or `unrestricted` / `unsupported` (the default) when the agent takes no directory argument and simply reads what is mounted. Neither of those disables projects. A definition whose [system prompt delivery](15-custom-agents.md#system_prompt) is `none` or missing still receives the project description, at the start of its first prompt. A delivery through an `AGENTS.md` directory needs `additional_dirs = "flag"`. Over [ACP](#acp-launch-mode), a custom agent receives the directories as the session's working directory and additional directories. As with any definition change, you approve it again.

A launch that cannot work stops before the agent starts: `agent <name> cannot access the required project directories`, `project prompt cannot be delivered to <name>: <reason>`, or, for `projects = false`, an `agent_projects_disabled` refusal that names the definition file. Use another agent. The built-in agents that offer [ACP mode](#acp-launch-mode) cannot use it in a named project; use stdio mode. See also [runtime support](11-runtimes.md#projects-and-runtimes).

### Planning, read-only runs and worktrees

- **`--plan` is also read-only in a project.** Every repository, the project folder and the project and repository contexts are mounted read-only. This differs from the Default project, and means `--plan` cannot be combined with `docker()`.
- **`--read-only-workspace`** applies the same read-only mounts.
- **`--branch`, `--pr` and `--worktree`** select the branch or worktree for the **primary** repository. Every other repository gets a new session worktree on its own branch, mounted at its usual `/workspace/repos/<slug>` path. awman keeps them all after the session. Every repository must be a Git repository: a plain directory stops the command with `writable plain-directory binding <slug> cannot be isolated`.

### Other commands in a project tab

- `ready` checks and prepares images from the project's [setup source](07-configuration.md#choosing-the-setup-source). With project-owned setup, `ready --refresh` runs the Dockerfile audit across every bound repository and rebuilds the project images.
- With project-owned setup, `init` and [`project setup`](07-configuration.md#refreshing-the-dockerfile-with-an-agent) also prepare the project folder. With primary-repository setup, these commands use the primary repository’s setup; refresh in the project tab examines every bound repository.
- `edit …`, `new spec`, `new workflow`, `new skill` and `new agent` can author files from a project tab. With project-owned setup, project targets are written under the project setup folder; with primary-repository setup, they are written in the selected primary repository's setup tree. Global targets keep their global scope. Authoring that writes the workspace (an in-repo edit, a local work item, a new repository artifact) is refused when the workspace is mounted read-only; global artifacts and remote work items are edited through a draft and are not affected. `new skill --pull` remains a library-install operation.

### Not yet supported

Named projects run from the TUI or from shell commands using `--project` on the machine that holds the repositories. `awman remote` uses target-issued admission for remote commands issued from a named-project tab, as described in [API and remote mode](09-api-and-remote-mode.md#target-issued-project-admission). These are not available for named projects:

- named-project jobs submitted directly through the ordinary worker command API;
- squad tasks and work-server leases.

---

## Work item management

### Creating a work item

```sh
awman new spec
# or in TUI:
new spec
```

Prompts for a type (Feature, Bug, Task, or Enhancement), title and summary, then launches an agent to complete the work item from the configured template. Further questions and edits happen in the agent conversation. Dismissing an initial question aborts creation.

By default, awman writes to `aspec/work-items/` and uses `aspec/work-items/0000-template.md`. You can configure the paths explicitly:

```sh
awman config set workItems.dir docs/work-items
awman config set workItems.template docs/work-items/my-template.md
```

If the configured template is missing, creation fails before a file is written. See [Work item paths](07-configuration.md#custom-work-item-paths).

For headless creation, supply `--title` and `--prompt`; `--kind feature|bug|task|enhancement` selects the type (headless default: `task`). `--json` implies headless mode. Add `--yolo` to use the agent's configured most-permissive mode.

```sh
awman new spec --json --title "Retry failed uploads" --kind feature --prompt "Plan bounded retries and failure recovery" --yolo
```

In the TUI, **Ctrl+Enter** submits the summary and **Esc** cancels.

### Creating a spec from an existing work item

These examples use the default `workItems.source = "local"`, so the issue
seeds a new local spec. If your configured creation target is the same
provider scope as the referenced issue (the same GitHub repository or Linear
workspace/team), awman prevents duplicating it and recommends
`awman edit spec <ref> --amend` instead.

```sh
awman new spec --work-item github:84                                               # issue 84 on origin
awman new spec --work-item prettysmartdev/awman#84                                 # owner/repo shorthand
awman new spec --work-item https://github.com/prettysmartdev/awman/issues/84      # full URL
awman new spec --work-item linear:ENG-123                                        # Linear issue
```

Fetches the referenced item's title and body and gives them to the agent as source material for the new spec. `--prompt` adds a creation brief alongside it. Supported references include GitHub and Linear; see [work item sources](07-configuration.md#work-item-sources) and [GitHub and Linear integration](10-github-integration.md).

For full details on GitHub and Linear work items, authentication, and reference formats, see [GitHub and Linear Work Items](10-github-integration.md).

## Editing existing artifacts

`awman edit` launches an agent to change something that already exists. It never creates anything; use `awman new` for that. There is one leaf per kind of artifact:

```sh
awman edit spec linear:ENG-123 --amend   # reconcile a Linear issue with the code; interactive mode asks questions
awman edit workflow release              # the agent interviews you, then changes the workflow
awman edit skill review --global --amend             # reconcile a personal skill with what it actually does
awman edit agent custom --headless --prompt "Correct the model setting"
```

Every leaf takes one required `ref` that identifies the target:

| Command | `ref` | Where it is found |
|---|---|---|
| `edit spec <ref>` | A work item reference: a number, `github:84`, `linear:ENG-123`, `owner/repo#84`, or an issue URL | The configured work item source (see [work item sources](07-configuration.md#work-item-sources)) |
| `edit workflow <ref>` | A workflow name, or a path to a workflow file | `.awman/workflows/` or `aspec/workflows/` in the repo; `~/.awman/workflows/` with `--global` |
| `edit skill <ref>` | A skill name (`<library>/<skill>` for pulled library skills) | `.claude/skills/` in the repo (in a project tab, the [setup folder](#which-repository-folder-is-used)); `~/.awman/skills/` with `--global` |
| `edit agent <ref>` | A custom agent name | `.awman/agents/` in the repo; `~/.awman/agents/` with `--global` |

### Choosing the target and scope

Workflows, skills, and agents are looked up in the repo first. Add `--global` to look only in your personal `~/.awman/` store. If the name exists only in the other scope, awman says so and tells you to pass (or drop) `--global`. An ambiguous workflow name (for example `release.toml` and `release.yaml` side by side) lists the candidates instead of guessing. The built-in agents (`claude`, `codex`, and so on) are read-only; define your own with `awman new agent`. Resolution failures happen before anything is launched or copied.

### What the agent is asked to do

Interactive agents clarify the request with you as needed. Choose the starting brief with the same flags for every kind:

- **A brief.** Give `--prompt "..."` describing the change.
- **`--amend`.** The agent reviews the artifact against the available evidence and corrects what has drifted. For a spec that is the code that was written; for a workflow, the commands and files it references; for a skill, the behavior it describes; for an agent definition, the settings it declares. It keeps what it can verify, records what was intended, and reports what it cannot determine instead of guessing. `--amend --headless` can run without `--prompt`; any other headless edit needs one.

The agent launch flags (`--agent`, `--model`, `--overlay`, `--agent-flag`, `--auto`, `--yolo`) work as they do for `chat`. `--json` prints the outcome as JSON and implies `--headless`.

Headless authoring and editing use piped output. Interactive sessions use the
agent terminal; both wait for final output before returning to awman.

Agents can summarize their changes when finished, both in edit sessions and in
`new spec`, `new workflow`, `new skill` and `new agent` sessions. Their status appears in
TUI tabs and container windows just as it does during `chat`.

### How changes are saved

How an edit reaches its destination depends on where the artifact lives:

- **In the repo.** The agent edits the file directly through the `/workspace` mount and keeps its format (a YAML workflow stays YAML). When the agent exits, awman re-reads and validates the result.
- **Global, library, or outside the mounted checkout.** The agent works on a staged copy under the repo context (`scratch/edit/<id>/`), and awman publishes the validated files back to the real location when it finishes. Only the artifact's own files are published; any other file the agent created is reported as "not saved". For a skill, the whole skill directory may be edited. This needs a writable `context(repo)` overlay, which awman adds when you have not configured one. An explicit read-only `--overlay context(repo:ro)` is refused before anything is staged, even when a read-write context is also configured.
- **A remote work item.** The agent edits a private draft of the issue body, and awman uploads changes to the tracker *while the agent runs*. GitHub and Linear edits use the same live-save behavior; see [GitHub and Linear integration](10-github-integration.md#edit-an-existing-work-item).

`edit` and `new` (except `new skill --pull`) run their agent in a container.

Every edit, and every `new` authoring session, mounts the whole repository. Run from a subdirectory, awman asks the usual mount-scope question before it asks for a title or summary; choosing to mount only the current directory stops the command before anything is created, staged or launched.

An edit that changes nothing is a success.

### When something goes wrong

A run succeeds only if the agent exited cleanly **and** the result saved and validated. If either fails, the error names both problems when both happened.

- **Cancellation is not rollback.** Cancelling stops the agent, and awman still saves what is there. Remote changes already uploaded stay uploaded, and files already written stay written.
- **Remote conflicts pause publishing.** If the issue body changes elsewhere while you edit, awman keeps the draft and reports where it was saved rather than overwriting the other change. If a create may have succeeded but awman cannot confirm it, it does not retry the create; check the tracker and recover from the retained draft.
- **An invalid result is left in place.** If an in-repo edit leaves a workflow or agent that no longer parses, the file stays as written and awman lists the problems and paths. Run `awman edit` again to have the agent repair it. An artifact that was already invalid and is left unchanged is not an error.
- **Concurrent changes are never overwritten.** Before publishing a staged copy, awman checks that every original file of the artifact (including ones the agent left alone, such as an agent's Dockerfile or a skill's supporting files) is unchanged on disk. If any changed, nothing is saved and the draft is kept.
- **Retained drafts can be recovered.** If publishing a staged copy or syncing a work item draft fails, the stage directory or draft is kept and its path is printed. Copy your changes out of it, or re-run the edit after fixing the cause. A partial publication lists the files that were already written.
- **If the agent never started** (runtime unavailable, container failed to launch), nothing is changed and any staged copy is discarded.

### Editing agent definitions

Editing a custom agent definition does not approve or run it. After a change, awman reminds you that the definition must be approved again; review and approve it with `awman ready --agent <name>` (see [Custom Agents](15-custom-agents.md#security-and-approval)). The edit never builds an image or runs install steps.

---

## Skill collisions and warnings

A collision is two different sources holding a skill with the same name, such as a delivered `review` and a `review` in a repository folder your agent scans. The name is the skill's folder name. A skill folder that merely exists, is empty, or holds differently named skills is not a collision.

**A skill collision never blocks or delays a launch, never asks for approval and never changes a command's exit code.** This applies to Default and project sessions, workflows, squad tasks and worker jobs.

Each agent launch produces at most one collision warning, starting `skill collision:`, that lists every shared name with its sources, repositories and full paths, which copy wins, and what to change. It appears before the agent starts: in the TUI status log, on standard error from the command line, and as a warning message over the API. A workflow or squad can show it again for each agent it starts. It never includes file contents. When there are several groups, they are numbered:

```
skill collision: [1/2] skill 'deploy' in selected setup (/home/you/payments/.awman/skills/deploy) and repository discovery in web (/home/you/web/.agents/skills/deploy): the agent's own precedence decides. To resolve: rename or remove one of the two skills. [2/2] skill 'review' in overlay skill(review) (/home/you/.awman/skills/review) and agent settings for claude (/home/you/.claude/skills/review): the overlay skill(review) wins for this session. To resolve: rename or remove one of the two skills, or change the skill(review) overlay.
```

### Which skill wins

When two skills that awman delivers share a name, the first of these applies:

1. A project's selected setup skill replaces a global or library skill, including its supporting files. Files are never mixed.
2. A skill you named (`skill(NAME)` or `skill(LIBRARY/SKILL)`) beats one that arrived in bulk (`skill(*)` or a whole `skill(LIBRARY)`).
3. Your own global skill beats a library skill. It also beats a whole library of the same name; `skill(LIBRARY/SKILL)` still reaches into that library.
4. Between two libraries, the library whose name sorts first wins.

A skill awman delivers also replaces a same-named skill in the agent's own skills folder for that session. Your files on the host are not changed.

A skill in a **repository** folder is different: the agent's own rules decide whether it or the delivered skill is used, and the warning says so. Only names that awman also delivers are compared, in Default and project sessions alike.

### Resolving a collision

| The collision is with | What to do |
|---|---|
| Another skill awman delivers | Rename or remove one, or change which you request with `skill()` |
| A skill in your agent's settings folder | Rename or remove one of the two, or change the `skill()` overlay |
| A skill in a repository folder | Rename or remove one of the two. With primary-repository setup, you can instead point [`skills.setupDir`](07-configuration.md#project-skills) at a folder in the primary repository |
| A custom agent's repository folder | Also check [`repo_skill_discovery`](15-custom-agents.md#settings) in its definition |

### Other skill warnings

These are separate messages, without the `skill collision:` prefix, and do not block a launch either:

| The message says | What to do |
|---|---|
| The `skills.setupDir` folder does not exist | Create it, or change the setting |
| A folder is a link or cannot be read | Replace the link with a real directory, or choose another folder |
| A repository folder could not be fully listed, so overlaps with it may be missed | Optional: reduce its entries or fix its permissions |
| Setup skills are not delivered because the agent has no skills directory | Add `skills_dir` to the [custom agent definition](15-custom-agents.md#settings) |

---

## Creating skills

Skills are reusable instructions packaged as a directory containing `SKILL.md`.
Run `awman new skill`, provide a name and summary, and the agent authors the
instructions and any supporting files inside that skill directory. Continue
refining the skill in the agent conversation.

```sh
awman new skill
awman new skill --headless --title run-tests --prompt "Run the project tests and explain failures" --yolo
```

In a Default session, repository skills are saved in `.claude/skills/<name>/SKILL.md`.
In a named project tab with primary-repository setup, they are saved in the
[setup folder selected](#which-repository-folder-is-used) for the authoring agent;
if none exists yet, awman creates `skills.setupDir` when set, otherwise the first
folder that agent scans, otherwise `.agents/skills`. With project-owned setup they
go in `<project>/.awman/skills/`. In every case awman creates the folders only when
you create a skill. Creation refuses
an existing target. The seed includes YAML `name` and `description` frontmatter;
the agent follows the [Agent Skills specification](https://agentskills.io/specification)
and keeps supporting resources inside the selected directory.

The summary is multi-line: **Ctrl+Enter** submits in the TUI; a blank line or
**Ctrl-D** ends CLI input. `--title` and `--prompt` supply these answers for
headless or JSON sessions. `--json` implies headless mode.

### Project skills

In a project tab, `--project` says that the skill must belong to the current
project's own settings:

```
new skill --project
new skill --project --headless --title "review-changes" --prompt "Describe the project's review conventions"
```

The skill is written to `<project>/.awman/skills/<name>/SKILL.md`, and later
launches in the project deliver it read-only. The flag takes no value. It is not
the `--project <name>` option other commands use to choose a project, so
`new skill` cannot select one: run it in the TUI command box of a
[project tab](02-using-the-tui.md#tabs-in-a-project). It needs project-owned
setup.

It stops before asking any questions or starting anything when:

- **There is no current project,** including when run from your shell:
  `new skill --project requires a current named project with project-owned settings; open such a project, or omit --project for ordinary skill authoring`.
- **The project uses primary-repository setup:**
  `new skill --project requires project-owned settings; the current setup source is primary repository <path>. Omit --project to author in the selected primary repository, or use a project with project-owned settings`.

`--project` cannot be combined with `--global`, `--pull`, `--pull-all` or
`--subdir`. As with any new skill, an existing name is refused, and a read-only
workspace stops authoring.

### Global skills

```sh
awman new skill --global
```

Writes to `~/.awman/skills/<name>/SKILL.md` instead of the current repo. Use this to maintain a personal library of skills that travel with you across projects.

Global creation and editing use a private staged copy in the repository context, then validate and save the skill after the agent exits. The repository is mounted, but your home directory is not. These sessions require a Git repository and a container-capable runtime.

Global skills reach agent containers through the `skill()` overlay — `skill(*)` for all of them, `skill(<name>)` for one — in config or on the command line:

```json
{ "overlays": ["skill(*)"] }
```

```sh
awman exec workflow path/to/workflow.toml --overlay "skill(*)"
```

Once mounted, they appear as slash commands. See [Overlays](08-overlays.md).

### Editing a skill

```sh
awman edit skill review --global --amend
awman edit skill review --prompt "Mention the security checklist"
```

`awman edit skill <name>` changes an existing skill's `SKILL.md` and the other files in its directory. Skills in your global store (and pulled library skills, named `<library>/<skill>` with `--global`) are edited on a staged copy and published back when the agent finishes. See [Editing existing artifacts](#editing-existing-artifacts).

### Pulled skill libraries

Your global skills store isn't limited to skills you write. Published libraries can be pulled into it from GitHub and curated alongside your own, so one collection covers both:

```sh
awman new skill --pull https://github.com/obra/superpowers
awman new skill --pull github.com/obra/superpowers
awman new skill --pull obra/superpowers
```

All three forms refer to the same repository. The library is stored at `~/.awman/skills/.library/superpowers/`; the final repository name is used as the library name. By default, awman looks for skill directories under the repository's `skills/` folder.

To refresh a library you have already pulled, use its short name:

```sh
awman new skill --pull superpowers
```

To refresh every pulled library:

```sh
awman new skill --pull-all
```

If the skills are in a different folder, provide a relative path inside the repository with `--subdir`:

```sh
awman new skill --pull github.com/example/team-skills --subdir .agents/skills
```

The selected subdirectory is remembered, so later `--pull team-skills` and `--pull-all` refreshes continue to use it. A successful pull reports the destination, the subdirectory, and the skills it found, in this form:

```
Pulled 'team-skills' into <library-directory> (3 skill(s) found under .agents/skills/): review, test, release
```

`--pull-all` continues refreshing the other libraries if one library fails and reports the number that succeeded and failed, for example `Skill library refresh complete: 2 succeeded, 1 failed.` Every reachable library is still refreshed, but the command exits non-zero when any library failed, so a scripted or CI refresh notices. When none have been pulled, it reports `no skill libraries pulled yet` and exits successfully. A short-name refresh for a library that has not been pulled yet reports that the library has not been pulled and directs you to use the full GitHub slug.

Pulled libraries are fetched, managed content. Refreshing one hard-resets its directory to the upstream version, so hand edits inside `~/.awman/skills/.library/` are discarded. Put personal skills in `~/.awman/skills/<name>/` instead. Pull operations are non-interactive, run entirely on the host as plain `git` commands (no container is launched), and do not create or edit a skill body.

awman only ever refreshes directories it created under `~/.awman/skills/.library/`, and never deletes or overwrites anything else. A pull is refused, with the offending path named, when:

- the target already holds something that is not an awman-managed clone (no `.git/` or no `.awman.json`);
- the target is a symlink rather than a real directory;
- the library was pulled from a different owner with the same repository name;
- the clone's git `origin` no longer matches the source recorded in its `.awman.json`.

In each case, remove the named directory yourself if you want to replace it.

Mount a pulled library with `skill(<library>)`, or one skill from it with `skill(<library>/<skill>)`. Each of its skills appears in the agent under its own name (for Claude, `~/.claude/skills/<skill>/`). See [Overlays](08-overlays.md).

### Flags

| Flag | Description |
|------|-------------|
| `-n`, `--headless` | Run the authoring agent in print mode |
| `--title`, `--prompt` | Supply the name and summary |
| `--json` | Print the outcome as JSON; implies headless mode |
| `--yolo` | Use the agent's configured most-permissive mode |
| `--global` | Write to `~/.awman/skills/<name>/` instead of the current repo |
| `--project` | Write to the current project's own skills folder ([project tabs](#project-skills) with project-owned setup) |
| `--pull <repo>` | Pull a GitHub skills library, or refresh one by its short name |
| `--pull-all` | Refresh every previously-pulled skills library |
| `--subdir <path>` | Use a different relative folder inside the pulled repository instead of `skills/` |

---

## Monitoring running agents

```sh
awman agents status             # one-shot snapshot
awman agents status --watch     # refresh the dashboard every 2 seconds
awman agents list               # list running agents
awman agents detail <id>        # inspect one agent
awman agents kill <id>          # confirm before stopping and removing
awman attach term_01J...        # attach to a terminal
awman attach cmd_01J... --step implement
awman attach cmd_01J... --read-only
awman squad attach task_01J... # shortcut for awman attach task_01J...
```

`agents status` shows a snapshot of running agents from the CLI or TUI. Add
`--watch` to keep refreshing the dashboard; in the TUI, press **Esc** to stop
the watch. `--json` emits a JSON snapshot and cannot be combined with
`--watch`.

When an agent reports program status, status and list views classify it as
waiting, errored, or done, and include its reported kind/message when
available. `idle` is shown as done. Agents without a report continue to use
the normal running/stuck states.

`agents list` accepts the aliases `ps` and `ls`. Use `--all` to include
stopped agents that remain eligible for cleanup, `--no-trunc` to show full
IDs, names and image names, and `--json` for structured output. The `-q` / `--quiet`
flag prints only agent IDs and cannot be combined with `--json`; this is useful
for scripts that remove every listed agent:

```sh
awman agents ls -q | xargs -n1 awman agents rm -y
```

`agents detail <id>` (alias: `inspect`) shows identity, lifecycle, resource,
and runtime information for an agent. Supply its ID, a unique ID prefix, or
its name; use `--json` for structured output.

`agents kill <id>` (alias: `rm`) stops and removes an agent after confirmation.
Pass `-y` / `--yes` to skip the prompt, as in the scripting example above.
Use `--json --yes` to emit the kill result as JSON without a prompt.

Status and kill operations report errors from the configured runtime instead
of treating a failed listing as an empty result. For example, if Docker is
unavailable, `agents status` and `agents kill` surface the runtime failure
rather than reporting that no agent exists. Restore runtime availability and
retry.

`awman attach` connects to a daemon terminal without taking ownership of the
agent. Give it a `term_` terminal ID, a `cmd_` command ID, or a `task_` squad
task ID. Use the full ID. A command target selects its
open terminal, or its most recent terminal if none remain open; use
`--step NAME` to select a workflow step by name. A task target selects the
active squad run. `awman squad attach <task>` is a shortcut for the same task
target.

In the CLI, press **Ctrl-C** or **Ctrl-\\** to detach the viewer and leave the agent running. With
`--read-only`, the viewer never requests input control or resizes the agent's
terminal. For ordinary terminals, the first local viewer gets control; other
viewers can watch until it is released. Squad task terminals let authorized
local viewers transfer control by typing or explicitly resizing the terminal.
When a TTY is
present, agent output is filtered before it reaches your host terminal: unsafe
control strings are removed and program-status reports are sanitised and
re-encoded. In the TUI, a command or task target is followed as a whole run:
every terminal of the run appears in container windows, with the workflow overview alongside (see [Attaching to a running workflow](05-workflows.md#attaching-to-a-running-workflow)). A squad run also has its own [task tab](12-squad.md#squad-in-the-tui) that needs no attach. **Ctrl-C** or **Ctrl-\\** detaches a TUI viewer without ever cancelling the run, whatever it is showing.

If control is refused, attach prints one notice and continues watching read-only.
`--step` applies to command and task targets; a terminal ID already selects one
specific terminal and cannot be combined with `--step`.

A new attach also replays up to the last 256 KiB of that terminal's output,
before showing its current screen. The visible history is limited by the viewer:
the TUI uses `tui.scrollbackLines` (10,000 lines by default), while the CLI uses
the host terminal's scrollback. The buffer discards the oldest bytes first. If
any have been evicted, awman marks the replay as truncated and shows the notice
“earlier output was not retained; scrollback starts later”. It may trim the
replay's beginning to a safe terminal boundary. Terminal output history is kept
in memory; a daemon restart removes it. Redraw-heavy full-screen programs can
leave noisy scrollback. If a program
is still using the alternate screen and the replay is truncated, awman skips
the history and shows its current screen instead.

Use repeatable `--annotation namespace/name=value` options to label a viewer
subscription, for example `--annotation rex/block=blk_42`. Keys use lowercase
letters, digits, dots, and hyphens around one `/`; values cannot contain
control characters. Annotations appear unchanged on the viewer's
`terminal_control` and `terminal_viewer_detached` events.

The API exposes the `status` snapshot, `list`, `detail`, and `kill` commands;
API `kill` calls must include `--yes`. `awman attach` and `status --watch` are
available only in the CLI and TUI.

Status and list output include a source marker for each agent. Ordinary user
sessions are marked `session`; an agent your squad launched is marked
`squad:<task>`, such as `squad:issue-triage`. This marker identifies which task
owns the background evaluation or generated workflow. It can appear even if
you have never enabled squad; it does not indicate a problem with a regular
session. See [Squad](12-squad.md) for task management and unattended execution.

---

## Agent authentication

awman mounts supported on-disk credentials or passes the host environment variables you select with `env()`. Host keyring credentials are available only where awman explicitly stages them; see the per-agent paths below.

For Claude Code, awman reads your OAuth credential from the macOS Keychain (service: `Claude Code-credentials`) — or, on non-macOS hosts, from `~/.claude/.credentials.json` — and writes an awman-authored `.credentials.json` (access token, expiry, and scopes only) into the staged `~/.claude` directory that's mounted into the container. Your refresh token is never captured from the host credential and never mounted into a container.

While the session is running, a background monitor tracks the token's expiry and, before it runs out, pings your host's local Claude Code installation using the same check as `awman ready`. awman then atomically rewrites the staged credential file for matching live sessions. Whether the running agent reloads it depends on its native credential cache. If the host can't refresh, awman keeps the last-known-good token, warns you, and retries. A workflow step that exits with a recognized authentication error gets one automatic retry when a replacement credential is available. See [Control credential refresh](07-configuration.md#control-credential-refresh-agentsauthrefresh) to change the refresh threshold or turn this off.

Credential-update operations are not yet advertised in `/v1/status`: production launch enrollment and owned credential restarts are unavailable. A restart request is refused before stopping the current execution. Legacy refresh on Windows retains process-local serialization and logs that cross-process locking is unavailable.

The token value is never shown in displayed container commands; the mounted `~/.claude` directory appears only as an ordinary bind-mount path.

| Agent | Auth mechanism |
|-------|---------------|
| `claude` | OAuth credential read from macOS Keychain (or `~/.claude/.credentials.json`), delivered as a live-refreshed `.credentials.json` file in the staged `~/.claude` mount — never as an env var |
| `codex` | Selected `~/.codex/` settings and file-backed `auth.json` copied privately; or `OPENAI_API_KEY` through `env()`. Each container launch also receives a private temporary SQLite directory at `$HOME/.codex-sqlite`. |
| `opencode` | Selected `~/.config/opencode/` config and `~/.local/share/opencode/auth.json` copied privately when present; or provider key through `env()` |
| `opencode-v2` | Provider key through `env()` (for example `env(ANTHROPIC_API_KEY)`). A private copy of `~/.config/opencode/` is seeded one way; nothing is mounted live and logins made inside the session are discarded |
| `cursor` | `CURSOR_API_KEY` through `env()` or a secret overlay. No host `~/.cursor/` is mounted; Cursor's state lives in a private per-launch directory |
| `antigravity` | Google account credential staged under `~/.gemini/antigravity-cli/`, or `GEMINI_API_KEY` through `env()` when `modelProvider` is `gemini` |
| `copilot` | Selected `~/.copilot/` settings copied privately, including any file-backed token in `config.json`; or GitHub token via `env()` overlay (`COPILOT_GITHUB_TOKEN`, `GH_TOKEN`, or `GITHUB_TOKEN`) |
| `cline` | Selected `~/.cline/data/` settings and credentials copied privately (current provider settings are in `settings/providers.json`) |
| `aw` | No login. Keys named by the manifest, passed through `env()` or a secret overlay. Manifests and plugins from your aw home are copied privately |

`env()` overlays pass named host variables into the agent container. Automatically delivered host settings use private copies; changes inside the container are discarded when the execution ends. Account credentials in those copies remain secrets. Explicit directory overlays have their own mount permissions.

A login that awman delivers as a file is masked like an `env()` value: every text value of 20 characters or more in the agent's login file shows as `***` in agent output, logs, API events and saved history. Shorter values, such as a plan or provider name, and email addresses stay readable; other long values in the file, such as an account ID, are masked with the tokens. Copilot and Cline keep the login in a settings file (`config.json` and `settings/providers.json`), so other long values in that file, such as a model id or a folder path, are masked in that agent's output too.

What you type into an agent's terminal is shown as you type it, without delay, also when it is a value that awman masks. The terminal's replay, the command log and API events then show it too. The value is masked again when the agent redraws it with other text or prints it later.

awman never follows or copies links when it makes these copies. If a selected entry in an agent's host settings directory is a symbolic link, a special file or a hard link, the launch is refused before the container starts. The error names the entry and the fix: replace a link with a regular file (for example, copy the link target in its place) or remove it, then retry. A directory over the copy limits is handled separately; see [When host settings are too large](#when-host-settings-are-too-large). A settings file that the host agent rewrites while awman copies it, such as `~/.claude.json`, is read again a few times before awman gives up and asks you to retry once that program is idle.

For Codex container launches, awman sets `CODEX_SQLITE_HOME` and a `sqlite_home` CLI override to the private directory, so a host `config.toml` setting cannot redirect the database outside that directory. The directory is removed after the container or microVM exits. File-backed `auth.json` is also copied separately for each execution; session changes do not update host credentials.

### When host settings are too large

awman copies an agent's selected host settings into every session and never copies part of them. Each settings directory (for example `~/.codex` or `~/.claude`) has a **byte limit, 128 MiB by default**, and an **entry limit, 5,000 files and folders by default**. The same limits, refusal and recovery apply to every built-in and [custom agent](15-custom-agents.md#host-settings-copy-limits-and-exclusions). Plugin caches and other large folders count when the agent's selection includes them, so a directory that grows over time can eventually cross a limit.

A launch over a limit stops before any agent starts. The message names the agent, the settings directory, which limit was crossed, the key and layer that set it, and the commands that fix it. The path where counting stopped is context only; it is not necessarily the cause. In the TUI, in the interactive CLI and in a CLI relayed through the daemon, awman instead opens a recovery question and continues your command from the same point once you choose. Your task, flags and options are kept.

| Key | Choice |
|---|---|
| `s` | Show what uses the space, one folder level at a time, largest first |
| `l` | Change the byte and entry limits (a complete measurement adds 25% headroom before rounding, a partial measurement suggests doubling the exceeded limit, both capped at the allowed maximum) |
| `x` | Choose paths to leave out of the copy |
| `o` | Retry once with these changes, writing nothing (offered when there are changes) |
| `v` | Save for this agent and retry (offered when there are changes and a file you may write) |
| `r` | Retry without changes |
| Esc | Cancel the launch (exit 130); nothing is written |

Nothing is chosen for you: no path is preselected, and awman never raises a limit by itself. A second failure after a retry returns to the overview, says the retry was refused too, and shows the new figures with your changes kept.

During a slow size check, Esc stops measuring and returns to the overview with the counts so far. Ctrl-C cancels the launch.

An empty answer to a limit question keeps the current value, also after a mistyped one. A path to leave out can be typed as the views show it, such as `~/.codex/plugins/cache/`. On the save review, Enter saves and `n` or Esc goes back without writing.

**One launch or saved.** `o` applies your changes to this launch, and to later steps of the same command, and writes nothing. `v` asks where to save: the global file, this repository, or the named project, each with its file path, and shows the exact keys before writing. Only that agent's `agents.hostSettings.overrides.<agent>` keys are written. A scope a higher layer overrides is offered as `overridden by <layer>`, and the retry uses your chosen values. The higher layer still wins on future commands. A project with project-owned setup has no repository choice. A saved value applies to every later launch in its scope, so choose the narrowest one that fits. See [Host settings limits](07-configuration.md#host-settings-limits) for keys and precedence.

**Leaving paths out.** An excluded path is not copied into the session. Only paths you exclude are omitted, and nothing is deleted from your computer. Excluded paths may hold plugins, credentials or permission rules, and awman cannot tell which: leaving them out can remove plugins or sign-in from the session, or restrictions your host agent normally enforces there. An exclusion never removes awman's own launch-policy checks. Prefer excluding what you know is a regenerable cache.

**Cost of raising a limit.** Selected settings are copied for each launch of that agent, for each settings directory, and removed when the session ends. Larger copies take longer to start and need temporary disk space for each running session. For agents with multiple settings roots, recovery shows their combined file-byte budget and the sum of observed sizes; observations remain lower bounds when other roots are unmeasured. Generated files and temporary overhead need additional space. Excluding a cache is usually cheaper than a bigger limit.

```sh
# One launch, built-in agent: raise the limit
awman exec prompt "update the changelog" --agent codex \
  --set agents.hostSettings.overrides.codex.maxBytes=256MiB

# One launch: leave a cache out (this list replaces any saved list)
awman chat --agent claude \
  --set agents.hostSettings.overrides.claude.exclude=.claude/plugins/cache

# Save the same choices
awman config set agents.hostSettings.overrides.codex.maxBytes 256MiB
awman config set agents.hostSettings.overrides.claude.exclude .claude/plugins/cache
```

Some users reported getting past this error by deleting a plugin cache directory on the host. That is a reported workaround, not a guaranteed safe repair: the directory may hold plugins your agent expects, and awman does not recommend deleting host files. Excluding the path leaves your host files untouched.

In unattended runs (`--headless`, `--json`, the API, workers, squad runs and queued jobs) awman never asks: the launch fails with exit code 2 and the commands to fix it. See [Host settings copy limits in automation](09-api-and-remote-mode.md#host-settings-copy-limits-in-automation). `--yes`, yolo and auto-approval never raise a limit or exclude a path.

### Host settings injection

For Claude sessions, awman also mounts sanitized copies of your Claude Code settings so the agent starts pre-configured with your model preferences, plugins, and onboarding state:

| Host file | Container path | Notes |
|-----------|----------------|-------|
| `~/.claude.json` | `$HOME/.claude.json` | `oauthAccount` field stripped to prevent broken auth state. Your per-project history (the `projects` entries) is not copied; the container's `/workspace` starts out trusted instead |
| `~/.claude/settings.json` | `$HOME/.claude/settings.json` | Model preferences and plugins in the staged settings directory |

Your original files are never modified. The copies are created in a temporary directory before each launch and cleaned up when the container exits.

---

## aw (agent-wasm)

[aw](https://github.com/prettysmartdev/aw) is a built-in agent named `aw`. It runs like any other: `awman chat --agent aw`, TUI tabs, `exec prompt`, and workflow steps with `agent = "aw"`. It differs from the other built-ins in one important way: aw has no login and no default setup. What it can do comes from a **manifest** that you write. A manifest lists the model, the tools, and other components ("hooks"), with the permissions each one gets.

awman ships no manifest, never runs `aw init` for you, and never rewrites your manifest.

### Set up aw

1. **Create a manifest.** Put it in one of these places:

   - `~/.aw/manifests/default.toml` or `~/.config/aw/manifests/default.toml` on your host, for all your repositories. If `~/.aw` exists, it wins, even when it is empty.
   - `aw.toml` in your repository.

   The easiest way is `aw init`, which writes the host manifest. It needs aw on your host, but only for this: sessions use the aw in the container image. You can also write the file yourself or copy one from another machine. The bundled image recipe currently installs aw v0.3.0; you choose the container's version through `.awman/Dockerfile.aw`, and awman imposes no version gate.

2. **Choose the tools you want.** `aw init` asks before it adds anything that touches files:

   | Choice in `aw init` | What it adds |
   |---|---|
   | Accept file access | File tools (`aw:tools-fs`) and project instructions from `AGENTS.md` in the working directory (`aw:context-system`) |
   | Accept manifest tools (optional) | `aw:tools-manifest`, which lets the agent edit its manifest |

3. **Add shell commands and skills yourself, if you need them.** `aw init` adds neither. Without the shell hook the agent cannot run commands or tests, and without the skills hook it ignores skills that awman delivers.

   ```toml
   [[hook]]
   name = "shell"
   kind = "tools"
   source = "aw:tools-shell@0.3"
   permissions = { process = ["sh"], env = ["PATH", "HOME"], fs = [{ host = "{cwd}", mode = "rw" }] }

   [[hook]]
   name = "skills"
   source = "aw:skills@0.3"
   permissions = { fs = [{ host = "{home}/.agents/skills", mode = "ro" }, { host = "{cwd}", mode = "ro" }] }
   ```

4. **Pass your model key to the container.** A manifest reads a key with `env`, for example `api_key = { env = "ANTHROPIC_API_KEY" }`. Name the same variable in an `env()` overlay or a secret overlay; awman never passes a variable just because a manifest mentions it.

   ```sh
   awman config set overlays "env(ANTHROPIC_API_KEY)"     # or per run: --overlay "env(ANTHROPIC_API_KEY)"
   ```

   If a hook also needs the key from a shell command, add its name to that hook's `env` permission. A private component registry also needs `env(AW_REGISTRY_AUTH)`.

5. **Build the image and check the setup.**

   ```sh
   awman ready --agent aw
   awman chat --agent aw
   ```

awman warns when a manifest names a variable that the launch will not deliver. This covers hooks, plugin hook configuration and `permissions.env`. The warning names the hook and the fix:

```
aw hook "model" needs ANTHROPIC_API_KEY, which this launch does not pass. Add --overlay "env(ANTHROPIC_API_KEY)".
```

If an overlay names the variable but it is unset on your host, the warning says that instead. A workflow run shows each warning once. The launch continues; if a hook needs the value, aw fails with `AW0114`. Values are never printed.

For API, worker and Squad-managed hosts, the manifest and variables must be available to the process that executes the job, on that machine.

### Chat, prompts and slash commands

`chat` opens aw's own terminal chat. A seeded chat or interactive `exec prompt` passes your task with `--message`, and `--headless` runs `aw -p`, which prints the final answer on stdout and tool activity on stderr. awman never switches aw to its stdio protocol, and aw does not support [ACP mode](#acp-launch-mode).

As in aw itself, a seed that is a known `/command` runs that command, and an unknown lone `/word` fails. With `--headless`, the text is always a plain task.

`--model NAME` is passed to your manifest's model hook. `--model`, `--approval` and appended project instructions are options that manifest hooks provide. If your manifest removes a hook or hides an option, aw's own error is shown; awman does not drop the request and continue.

### aw permission modes

| awman flag | aw |
|---|---|
| *(none)* | aw asks for approval according to the manifest |
| `--yolo` | `--approval allow-all`: tool calls are approved. It does not approve manifest changes that widen access, or answer every question |
| `--auto` | Refused when you pass it: aw has no equivalent. A default is not applied, with a warning |
| `--plan` | Refused: aw has no plan mode. Use [`--read-only-workspace`](#--read-only-workspace) to protect files |
| `agents.yolo.disallowedTools` | A `--yolo` launch is refused while a list is set |

An implied `--yolo` (the HTTP API default, `--dynamic` and Squad runs) works as for every other agent. A headless run has nobody to answer an approval question, so pass `--yolo` if the task must use tools without asking.

Without `--yolo` you can choose how aw asks with `--agent-flag=--approval=ask` or `--agent-flag=--approval=allowlist`. Together with `--yolo`, also an implied one, they are refused; for an API command, add `--yolo=false`.

`--agent-flag` and `agents.flags` cannot override what awman controls: `-s`/`--stdio`, `-p`/`--prompt`, `--message`, `--resume`, any other `--approval` value, `--`, and aw subcommands such as `run` or `init`. A word that is not an option or an option's value is refused, whatever it says. Write combined short flags separately.

### Which manifest is used

For a new session, awman takes the first of:

1. `-m PATH` or `--manifest PATH` in `agents.flags.aw` or `--agent-flag`
2. `AW_MANIFEST`, passed with an `env()` overlay: a path if it contains `/` or ends in `.toml`, otherwise the name of a manifest in your aw home
3. `aw.toml` in the agent's working directory (parent directories are not searched)
4. `manifests/default.toml` in your host aw home

Paths are **container paths**, such as `/workspace/tools/aw.toml`, or relative to the working directory, such as `../aw.toml`. A selected path that does not exist is an error; awman does not fall back to another manifest. If there is no manifest at all, the launch stops before any image is prepared and lists the places awman looked.

```sh
awman chat --agent aw --agent-flag=--manifest=tools/aw.toml
```

`AW_MANIFEST` and `AW_FORK` on your host reach aw only through an `env()` overlay. If one is set and no overlay names it, awman tells you that the launch does not use it.

However the manifest was selected, awman starts aw with `-m` and the full container path of that one manifest. aw then loads it without asking again.

### Approving a manifest

A manifest decides which code runs with your keys. awman asks you to approve it when anything it loads comes from a place the agent can write to, such as your repository or a `dir()` overlay, or when repository configuration selects or changes how aw starts. This applies even if you pointed at it with `-m`. A manifest that uses only files from your own host aw home needs no approval.

**When awman asks.** Every interactive launch asks when the approval is missing: `chat`, `exec prompt`, `exec workflow` and `ready`, in the CLI and the TUI. To approve ahead of time, for example before an unattended run, use `ready`:

```sh
awman ready --agent aw
```

`ready` reviews what a launch with the same options would use. Repeat the launch's `--agent-flag`, `--overlay` and `--branch`, `--pr` or `--worktree` options:

```sh
awman ready --agent aw --agent-flag=--manifest=tools/aw.toml --branch feature-x
```

With `--branch` or `--pr`, `ready` creates the worktree if it does not exist yet, and the launch then reuses it. These options need `--agent aw` and cannot be combined with `--prepare-only`.

**What the review shows**, in this order:

1. The manifest's path, how it was selected, and the workspace the approval is for
2. The permissions of each hook and plugin, and the names of the variables they read, never the values
3. Other inputs: repository-level `agents.flags.aw` entries, local components, plugins and process configuration files
4. The manifest, line by line
5. Digests, including the sibling lock's (`aw.toml` → `aw.lock`, `other.toml` → `other.lock`) or "absent"

If you approved this manifest before, the review shows only what changed since then, with lines marked `-` (before) and `+` (now).

- `--yes` and `--yolo` never approve a manifest. `--headless`, `--json`, the API, workers and Squad never ask; they fail with `aw_manifest_untrusted`, which names the manifest.
- Any change to an approved file asks again, including adding a missing lock or changing a file's executable bit. Workflow steps and retries are checked each time, in the worktree that will actually run.
- awman remembers your last eight approvals of each manifest. Worktrees of one repository share them, and going back to a version you approved earlier does not ask again.
- A component loaded from a `path` in your repository must be pinned by the lock or by the hook's `sha256`. To pin it, run `aw update -m <manifest>` and keep the lock.
- **Commit a complete lock to be asked only once.** Without a lock, the first run writes one, which changes what you approved, and the next launch asks again. This applies to any hook or plugin that is not pinned yet. Run `aw update -m <manifest>` before you approve, if you have aw on your host. awman warns on every launch whose manifest has no complete lock.
- A path in the manifest may start with `..`, such as `../shared/x.wasm`, as long as it stays inside your workspace or another mount. `..` after a directory name is refused.
- Links, hard links, special files and oversized files are refused, also in your host aw home. There, files must also belong to you and not be writable by everyone.

Approvals are kept in `~/.awman/trusted-aw-manifests.json` and are separate from [custom agent](15-custom-agents.md) approvals. See [Security & Isolation](04-security-and-isolation.md#aw-manifests).

### Settings and paths in the container

Each launch gets a private copy of `manifests/` and `plugins/` from your active aw home, within the [host settings copy limits](#when-host-settings-are-too-large). Your host files are never changed, and changes to the copy are discarded when the session ends, except for [forks](#read-only-workspaces-edits-and-forks). State, history, logs, trust records, plugin data and aw's compiled cache are not copied. awman does not follow a relocated `AW_HOME` or `XDG_CONFIG_HOME` on your host; `ready` and launches warn if you set one (an `AW_HOME` that points at `~/.aw` is fine).

A manifest written for your host may need adjusting:

| In your manifest | In the container |
|---|---|
| `{cwd}` | The agent's working directory |
| `{home}/…` | The container user's home. Delivered skills are in `~/.agents/skills`; anything else needs a mount |
| An absolute host path in a `fs` permission | Not mounted. Add `dir(HOST:CONTAINER:ro)` at the path the manifest expects |
| A relative component path inside your aw home | Works, if the file is under `manifests/` or `plugins/` |
| A component elsewhere on your host | Move it into your aw home, publish it, or mount its directory |
| A registry component | Fetched according to the lock; see [Component cache and network](#component-cache-and-network) |
| A native program or MCP server | Must be installed in `.awman/Dockerfile.aw`; host programs are not copied |
| A shell hook's `env` list | Only variables actually delivered by an overlay exist |
| A model or service on `localhost` | `localhost` is the container. Use your runtime's host address and allow it in the hook's `http` permission |

These environment variables cannot be passed into the container, because they would move aw's settings, state or components: `HOME`, `AW_HOME`, `AW_CACHE_DIR`, `AW_DEV_COMPONENTS` and `XDG_*_HOME`. `AW_STATE_DIR` and `AW_DATA_DIR` are refused only together with a [settings profile](#settings-profiles-and-resume). For the same reason, `--cache-dir` and a `dir()` overlay over `~/.cache/aw` (or all of `~/.cache`) are refused: aw runs compiled code from that cache.

### Additional directories

Extra repositories in a [named project](#agent-sessions-in-a-project), project setup folders, and awman's own `/awman` directory (for [context directories](08-overlays.md), work items, output files and long prompts) are passed to aw with `--add-dir`. A hook only sees them if it grants `{add-dir}`, as the `aw init` file tools do. Without that grant aw refuses with `AW0162`. Read-only mounts stay read-only whatever a hook grants.

### Component cache and network

The aw image comes with aw's default components, the two starter models, the file, project-instruction and manifest tools, and the shell, skills and journal components already compiled, so a manifest that uses those versions starts without downloading them. Other components or versions are fetched from their registry, which needs network access. The cache is specific to the aw version and CPU architecture; rebuild the image (`awman ready --build --agent aw`) after you change the aw version in `.awman/Dockerfile.aw`.

Allow your model provider, and the component registry if you use other components, both in the manifest's `http` permissions and in any restricted [network policy](11-runtimes.md#network).

### Read-only workspaces, edits and forks

- Changes the agent makes to a repository `aw.toml` or lock are ordinary workspace edits, and the next launch asks you to approve them again. During the session aw applies its own rules: it asks you before it accepts a change that widens access. In a `--headless` run nobody can answer, so aw refuses a request to widen it (`AW0230`).
- The configuration files that a manifest's native programs read, such as a plugin's `mcp.json`, are read-only in the container. Edit them on your host and approve the change at the next launch.
- With `--read-only-workspace`, aw cannot write a lock. If yours is missing or incomplete, awman warns and starts aw anyway, and aw may then stop with its own error. Run `aw update -m <manifest>` first.

**Forks.** With `--fork`, aw saves manifest changes to a new manifest and leaves the original alone:

```sh
awman chat --agent aw --agent-flag=--fork
```

`AW_FORK=true` with an `env(AW_FORK)` overlay does the same. aw creates the fork on the first change you accept; until then the session uses the original. When the session ends, awman keeps the fork and its lock and tells you how to run it:

```
aw: kept fork workspace-fork-1 for this worktree. Run it with --agent-flag=--manifest=/opt/awman/aw-forks/workspace-fork-1.toml
```

Pass the manifest in the same worktree to run the fork:

```sh
awman chat --agent aw --agent-flag=--manifest=/opt/awman/aw-forks/workspace-fork-1.toml
```

- A kept fork belongs to the worktree of the session that made it. If that session used `--worktree`, `--branch` or `--pr`, the printed line starts with `--worktree PATH`; keep it. In another worktree awman says that it has no such kept fork.
- A kept fork runs only when you select it. `--fork` alone always starts from the original.
- You review a kept fork like a repository manifest: an interactive launch asks once. For unattended runs, approve it first with `awman ready --agent aw` and the same `--agent-flag`.
- Kept forks are read-only in the container. Add `--agent-flag=--fork` to save further changes to another fork.
- awman names the forks, with the next free number. A fork of your workspace's `aw.toml` is called `workspace-fork-1`, after the directory it is in.
- Only the manifest and its lock are kept. A fork without a lock is not kept, and awman says so. A plugin that the agent added during the session is not kept either.
- awman keeps up to 20 forks per worktree and then drops the oldest. They are in `~/.awman/aw-forks`, never in your host aw home.
- When awman removes a worktree, it removes that worktree's forks. If you remove a worktree with `git worktree remove`, delete its directory under `~/.awman/aw-forks` yourself.
- `--agent-flag` replaces your configured `agents.flags.aw` for that run, so repeat any entries you still need.

Forks that you make with aw on your host stay in your aw home. Select one by name with `AW_MANIFEST`.

### Status and workflows

aw reports its own status to the terminal (idle, working, waiting for permission or an answer, done, error). In workflows, including [dynamic ones](06-dynamic-workflows.md) and [Squad](12-squad.md) tasks, `done` or `idle` after work has started can complete a step, a waiting agent never does, an error or a non-zero exit fails it, and Ctrl-C cancels. `AW_PROGRAM_STATUS=off`, or `program_status`/`osc` set to `off` in the manifest, turns the reports off. `--headless` runs report no status.

`--automation` works on a best-effort basis with aw and needs `--settings-profile` and an interactive session. `--automation=require_full` is refused (`status_support_insufficient`), and headless automation is not available. You can send the next task once aw reports `done` or `idle`.

API output for aw is plain text: there is no structured `final_message` or `step_activity`.

### Settings profiles and resume

With `--settings-profile NAME`, awman keeps aw's conversations and nothing else. Manifests and plugins are copied fresh from your host each time.

```sh
awman chat --agent aw --settings-profile work
awman chat --agent aw --settings-profile work --agent-session 0197c3f2
```

When the session ends, awman prints the full command that resumes it:

```
aw conversations were kept without hook state. These hooks start fresh on resume: gate, skills
To resume this conversation: awman chat --agent aw --settings-profile work --agent-session 0197c3f2-5d1e-7a40-9c1b-2f6f0f3f9a11
```

If the session ran in a worktree you chose with `--worktree`, `--branch` or `--pr`, the printed command includes `--worktree PATH`.

`--agent-session` takes the full ID or its first 8 or more characters, if they match only one session of that profile. Resume does not repeat the earlier task. It uses the manifest recorded with the session, which must still exist and pass approval. An explicit `-m` must name the same manifest.

- **Hook state is dropped.** The conversation is kept whichever hooks you use, but nothing a hook saved is. A resumed session does **not** remember earlier "always" approvals, skills are activated again, and a hook that kept a journal or a counter starts a new one. awman names the hooks.
- **Damaged sessions are not kept.** awman lists each one with its reason (`These aw sessions were not kept. …`). The other sessions in the profile can still be resumed.
- **Forks.** A session you started on a [kept fork](#read-only-workspaces-edits-and-forks) resumes with that fork, as long as it is still kept. A session that created a fork resumes with the original manifest.
- **Other mounts.** A session whose manifest was mounted from somewhere else than the workspace, your aw home or the kept forks cannot be resumed.
- Remove `--state-dir` and `--data-dir` from your agent flags, and `AW_STATE_DIR` and `AW_DATA_DIR` from your overlays, before you use a profile. Without a profile they are accepted.

### Troubleshooting aw

| Error | What to do |
|---|---|
| `aw_setup_missing` | No manifest was found. Create one on the machine that runs the job (see [Set up aw](#set-up-aw)). If the message says that `~/.aw` takes precedence, move your setup there or remove the empty `~/.aw`. Also check your host settings exclusions |
| `aw_manifest_not_found` | The message says what selected the path: `--agent-flag`, `agents.flags.aw` or `AW_MANIFEST`. Fix that value; it is a container path or a manifest name |
| `aw_manifest_uninspectable` | Fix the cause the message names, for example a TOML error at a line and column, a link, a file that is too large or writable by everyone, two plugins with one name, or a path outside the container's mounts. If it says the manifest `was reviewed for another launch`, run the command again |
| `aw_manifest_unpinned_component` | Run the `aw update -m …` command from the message and keep the lock, or add the hook's `sha256` |
| `aw_manifest_untrusted` | Run `awman ready --agent aw` in a terminal, with the same agent flags, overlays and worktree as the launch |
| `aw_manifest_declined` | You declined the review; nothing ran |
| `aw_manifest_changed` | The named file changed during launch. Review it and run again |
| `agent_mode_unsupported` | Drop `--auto` or `--plan` |
| `agent_mode_conflict` | Remove the flag, word or variable the message names |
| `native_resume_unsupported` | The message says why: for example an ID that is too short, unknown or ambiguous, or a recorded manifest that is gone. Use more characters, restore the manifest, or start a new session |
| `AW0114` | A required variable is missing: add an `env()` overlay |
| `AW0162` | Grant `{add-dir}` to a hook |
| `AW0230` | The agent asked to widen the manifest and nobody could answer. The manifest is unchanged; edit it yourself, or use an interactive session |
| Unknown flag or `requires` error | Update the aw version in `.awman/Dockerfile.aw` and rebuild |

On Windows, awman cannot inspect aw manifests, so aw launches are refused.

**The host check in `awman ready`.** `ready` also asks the aw on your host for a one-line reply (`aw -p` with a fixed greeting). It tells you whether your key and model work, and never blocks container work:

| `ready` shows | Meaning |
|---|---|
| `Host auth: aw` | The aw on your host replied |
| `aw: host check skipped (hook "shell" may run programs). This does not affect containers.` | awman runs the check only for a self-contained default manifest: no plugins, no programs, no files beyond the working directory, and no relocated paths. The reason is in the brackets, for example `there is no default manifest` |
| `aw: not installed on this machine. This does not affect containers.` | You do not need aw on your host to run sessions |
| `aw: error AW0114 (run aw on this machine to see why)` | The aw on your host failed, with its own error code if it gave one |

---

## Cursor authentication

`cursor` authenticates with an API key from your Cursor account. Pass it with an `env()` overlay or a secret overlay:

```json
{ "overlays": ["env(CURSOR_API_KEY)"] }
```

Or per command: `awman chat --agent cursor --overlay "env(CURSOR_API_KEY)"`. awman reads the value from your host shell and injects it into the container; it is masked (`***`) in agent output, terminal replay and failure logs, and never appears in the launch arguments. awman does not mount a host `~/.cursor/` directory and does not run `cursor-agent login` for you.

---

## OpenCode 1.x and 2.x

awman has two separate OpenCode agents. They are installed, selected, ready-checked and run independently, each with its own image (`awman-{project}-opencode:latest` and `awman-{project}-opencode-v2:latest`), and `awman ready` verifies the version inside the image rather than trusting a host binary.

| | `opencode` | `opencode-v2` |
|---|---|---|
| OpenCode line | Any 1.x release | Any 2.x release |
| Launch | `opencode` | `opencode --standalone` (a private server, never shared with another run) |
| Host config | Private copies of selected `~/.config/opencode/` settings and `~/.local/share/opencode/auth.json` | Private copy of selected `~/.config/opencode/` settings, seeded one way; changes and logins are discarded when the session ends |
| Plugins | 1.x plugins and `plugin` setting | 1.x plugins and the `plugin` setting do not load |
| Provider keys | host credentials or `env()` | `env()` (for example `env(ANTHROPIC_API_KEY)`) |
| ACP | `opencode acp` | not supported |
| `--plan` / `--auto` | `--agent plan`; `--auto` accepted | `--plan` via private `default_agent`; `--auto` refused |
| `--yolo` | accepted, passes no flag | `--auto` |

Existing `--agent opencode` users keep OpenCode 1.x; adding `opencode-v2` never changes which version `opencode` runs. To try 2.x, run `awman chat --agent opencode-v2` (awman offers to download `Dockerfile.opencode-v2` and build it on first use) or `awman init --agent opencode-v2`.

OpenCode readiness now checks the image only and skips the former host authentication ping. Both versions receive private configuration copies; OpenCode 1.x has no `--yolo`: an explicit one is refused (use `--auto`), and a defaulted one is not applied, with a warning.

OpenCode 2 and Cursor accept an implied `--yolo` like every other agent, so you can use them with the HTTP API's default, in dynamic workflows and in Squad tasks. They have no equivalent of `--auto`: awman refuses one that you pass and leaves out a default, with a warning.

Its host config copy refuses symlinks (including intermediate directories), hard links, protected paths and special files, so policy files are never silently omitted. Make linked policy files regular files before launching. On platforms without secure descriptor-relative copying, an existing host config is refused; a missing config starts empty.

If an image holds the wrong major version, `awman ready` and launch refuse it, for example: `does not contain OpenCode 2: expected opencode 2.x, found 1.19.6. Update .awman/Dockerfile.opencode-v2 to install opencode 2.x and run 'awman ready --build'.`

Only a confirmed incompatible OpenCode major is a version compatibility gate. Missing or unparseable version metadata and failed probes warn and allow launch. Any minor, patch or prerelease of the selected major is accepted without a version warning. Cursor and the other agents have no version gate. To choose or upgrade an agent version, edit `.awman/Dockerfile.<agent>` and run `awman ready --build`; awman does not require its bundled template’s default version. Cursor’s generated image installs the current upstream CLI and awman does not disable its auto-updates.

`opencode-v2` interactive sessions started with `--model` use OpenCode 2.x's minimal interface (`mini`), which has no auto or plan mode, so combining `--model` with `--plan`, `--auto` or `--yolo` there is refused. An implied `--yolo` is left out instead, with a warning. Interactive `--plan` without `--model` writes `default_agent: "plan"` into the run's private copy of the config; your host config is untouched. Every `opencode-v2` launch prints a short note about the private configuration copy.

---

## Cursor modes

awman implements only the Cursor options below. Anything else is refused before an image build or launch, never silently dropped.

| Option | Behaviour |
|---|---|
| Interactive | `cursor-agent`, prompt as a positional argument |
| `--headless` | adds `--print --trust` and one `--output-format` (`text`, or `stream-json` when awman needs structured output such as API runs) |
| `--yolo` | adds `--force`; the only way awman passes `--force` |
| `--model <NAME>` | `--model <NAME>` |
| `--plan` | `--mode plan` (interactive and `--print`) |
| `--auto` | refused (unsupported) |
| ACP, allow/deny tool lists | refused |

---

Cursor prompts starting with `-` (after any leading whitespace) are refused to keep prompt text from becoming CLI options. Prefix a Markdown bullet list with a sentence.

## Antigravity authentication

Antigravity supports Google account sign-in and direct Gemini API access. Direct API access requires a matching setting and key.

### API key (`env()` overlay)

Set `"modelProvider": "gemini"` in `~/.gemini/antigravity-cli/settings.json`, then add `GEMINI_API_KEY` to your overlays config:

```json
{ "overlays": ["env(GEMINI_API_KEY)"] }
```

Or pass it per-command: `awman chat --agent antigravity --overlay "env(GEMINI_API_KEY)"`.

Get an API key from [Google AI Studio](https://aistudio.google.com/apikey). awman reads the value from your host shell and injects it into the container. The value is masked (`***`) in displayed Docker commands. `GOOGLE_API_KEY` and `ANTIGRAVITY_API_KEY` are not recognized by this auth path.

If you remove `GEMINI_API_KEY`, also remove `modelProvider: "gemini"`; otherwise `agy` exits at startup.

### OAuth token (`~/.gemini/antigravity-cli/` mount)

`settings.json` holds preferences, not the OAuth token. awman stages selected configuration from the host's `~/.gemini/` directory and seeds `antigravity-cli/antigravity-oauth-token` from the host credential store when available. It mounts the staged directory at the container user's `$HOME/.gemini`.

If no usable host credential exists, the private settings directory contains no injected OAuth token. Sign in with `agy` on the host first or configure the Gemini API key path above.

Changes inside the staged copy do not modify the host directory.

### Auth precedence

Antigravity uses the Gemini API key only when `modelProvider` is `gemini`. Without that setting it uses account sign-in.

### First-run setup (theme and data use)

Antigravity asks you to choose a theme and answer a data-use question the first
time you run it. Signing in does not answer them, and answering them does not sign
you in. awman copies the setup you already completed on your host into each fresh
container, so Antigravity can find it there instead of starting from nothing:

- `~/.gemini/antigravity-cli/settings.json` (your preferences, including
  `colorScheme`) and the completion record
  `~/.gemini/antigravity-cli/cache/onboarding.json` are copied into the session's
  private settings. The rest of the `cache/` folder, your history and your
  credentials are not selected by this.
- The completion record is copied unchanged. awman never marks setup as complete,
  never fills in a missing or `false` value, and never changes your data-use or
  telemetry choice. That choice belongs to your account, not to awman.
- Custom theme files under `~/.gemini/antigravity-cli/themes/` are not copied. A
  built-in `colorScheme` name carries over; a custom one is kept by name but its
  theme file is not delivered.
- Changes made inside the session, including answers to setup screens, apply to the
  private copy only and never update your host files.
- Excluding the file or a folder above it with
  [`agents.hostSettings.overrides.antigravity.exclude`](07-configuration.md#host-settings-limits)
  is honored; awman does not restore it. A setup record that is not a regular file
  (a folder, link or other special file) refuses the launch with the affected path.

#### When setup is incomplete

If you have not finished Antigravity setup on your host, the record is missing or
every completion flag is `false`. awman then behaves as follows when the session's
settings use the default Google account sign-in (no `modelProvider`) and a sign-in
credential is staged:

- A **blank interactive session** (`awman chat --agent antigravity`) opens normally
  and shows Antigravity's own setup, so you can answer it yourself.
- A launch that **supplies a task** to an interactive session, including
  workflow steps and `exec prompt` runs without `--headless`, is refused before the task is
  delivered. awman does not launch a host agent and does not answer the screens for
  you. The error code is `antigravity_setup_required` (exit code 2, HTTP 409) and it
  names the settings source, never your settings contents.
- A headless run (`--headless`, or `--agent-flag=--print`) is not refused on the
  basis of this record. Whether such a run needs completed setup is not established,
  so complete setup before relying on it unattended.
- A malformed record (not a JSON object, or a completion flag that is not a
  boolean) fails with a settings error on every route. Unrecognized or partial
  records, an explicit `modelProvider`, and a missing staged sign-in are not
  judged by awman; Antigravity's own checks apply. They are never treated as
  complete: a command-line launch that supplies a task warns that setup could not
  be confirmed.

To recover, finish setup yourself in a normal Antigravity session on your host (or
see the profile route below), remove the exclusion if you added one, and retry. An
answer given in an ordinary disposable awman container does not update your host
settings, so it will be asked again.

A marker that says setup is complete is not proof that your sign-in is valid;
missing or expired credentials still produce the usual authentication errors.

### Antigravity and settings profiles

An Antigravity [settings profile](#settings-profiles) keeps the CLI preferences
(`model`, `modelProvider`, `colorScheme`, `lightColorScheme`, `darkColorScheme`
and a `toolPermission` of `strict`, plus restrictive `exclude`/`deny` rules) and the
completion record. Only the boolean completion flags are retained, exactly as they
were: `false` stays `false` and an absent flag stays absent. Hooks, trusted
workspaces, telemetry and endpoint settings, and credentials are not retained.

The profile is seeded from your host the first time it is used. After that its saved
state wins; later changes on your host are not merged in. To complete setup in a
profile, run `awman chat --agent antigravity --settings-profile NAME` interactively,
answer the setup, and close the session normally; the profile keeps the recorded
completion flags for later launches.

A profile saved by an earlier awman used a different Antigravity layout and is
refused with a message to use a new profile name seeded from completed setup. The old
profile and its history are kept and you do not need to delete it to launch. awman
does not migrate it or reseed it from your host.

### Antigravity runtime coverage

The setup record is delivered through the same private settings copy on Docker,
Apple Containers and the builtin microVM; see
[Runtimes](11-runtimes.md#native-modes-profiles-and-automation-by-runtime). Queued project jobs
continue to refuse Antigravity because its settings are delivered as private files.

### Model configuration

Use awman's `--model <slug>` for one session; `agy models` lists available slugs. For a persistent choice, use `/model` in `agy` or edit `~/.gemini/antigravity-cli/settings.json`.

---

## Gemini is no longer built in

awman no longer ships a built-in `gemini` agent. That is awman's product choice. Separately, [Google ended Gemini CLI access for consumer Google-login and AI-plan accounts on June 18, 2026](https://developers.google.com/gemini-code-assist/docs/deprecations/code-assist-individuals); it did not shut Gemini CLI down for everyone, and enterprise subscriptions and paid API-key access continue.

Selecting `gemini` (`--agent gemini`, `agents.default: "gemini"`, a workflow step's agent) fails with an error naming the options below. awman never substitutes another agent and never rewrites your configuration.

1. **Use the built-in `antigravity` agent.** Run `awman chat --agent antigravity` once (awman downloads `Dockerfile.antigravity` and builds the image), then `awman config set agents.default antigravity` (add `--global` for every repo). Set up authentication as described in [Antigravity authentication](#antigravity-authentication).
2. **Define Gemini CLI as a custom agent** if you use an enterprise subscription or a paid API key: `awman new agent gemini`. Custom agents go through the normal review and approval step; see [Custom agents](15-custom-agents.md#example-gemini-cli).

A legacy top-level `agent` or `default_agent` key keeps its own moved-key error; use `agents.default`.

---

## Copilot authentication

awman mounts `~/.copilot/` when it exists, carrying `settings.json` and any token Copilot stored in `config.json` on a host without a usable keyring. Credentials in the host keyring are not available inside the container. You can also pass a token through an environment overlay:

```json
{ "overlays": ["env(COPILOT_GITHUB_TOKEN)"] }
```

Or pass it per-command: `awman chat --agent copilot --overlay "env(COPILOT_GITHUB_TOKEN)"`.

Copilot reads the following environment variables in precedence order:

| Variable | Description |
|----------|-------------|
| `COPILOT_GITHUB_TOKEN` | Dedicated Copilot token (highest precedence) |
| `GH_TOKEN` | Standard GitHub CLI token |
| `GITHUB_TOKEN` | Fallback GitHub token |
| `COPILOT_GH_HOST` | GitHub Enterprise hostname override |

The token must have the "Copilot Requests" fine-grained PAT permission, or be a standard GitHub OAuth token obtained via `gh auth token`. Values are masked (`***`) in all displayed Docker commands.

For GitHub Enterprise users, add `COPILOT_GH_HOST` alongside the token:

```json
{ "overlays": ["env(COPILOT_GITHUB_TOKEN)", "env(COPILOT_GH_HOST)"] }
```

---

## Custom agents and provider API keys

Agents that authenticate with provider API keys — Crush and Maki, for example, now shipped as [custom agent](15-custom-agents.md) examples — receive those keys from your host environment. Either list the variable names under `[auth] env` in the agent's definition, or pass them with `env()` overlays:

```json
{ "overlays": ["env(ANTHROPIC_API_KEY)"] }
```

Only variables present in your host shell are injected, and values are masked (`***`) in all displayed Docker commands. See the Crush example (`awman new agent crush --from crush`) and [Migrating from crush and maki](15-custom-agents.md#migrating-from-crush-and-maki).

---

## Cline authentication

Cline's current CLI stores provider configuration and keys in `~/.cline/data/settings/providers.json`; older installations may still have `secrets.json` for migration. When `~/.cline/data/` exists, awman mounts it directly into the container at `$HOME/.cline/data`, so `cline auth` does not need to run again in every container.

No overlay configuration is needed — credentials travel with the auto-mounted directory.

If `~/.cline/data/` does not exist on the host, awman skips the mount. Configure Cline on the host with `cline auth` first, or authenticate inside an interactive session.

The mount is a live bind mount. Cline can update host credentials and session state while it runs.

To set up credentials on the host before running awman:

```sh
# Authenticate with Anthropic (example)
cline auth -p anthropic -k <your-api-key> -m claude-sonnet-5-5

# Verify credentials were written
test -f ~/.cline/data/settings/providers.json
```


## Preparing and checking agents

`awman init` creates the repository setup; `awman ready` checks the runtime, images, and agent authentication. Run `awman ready --refresh` after changing your project's toolchain so the agent can update `Dockerfile.dev`. Use `--agent NAME` to check a different agent. For all options, see the [command reference](14-command-reference.md#awman-ready).

On the builtin runtime, `ready` imports the selected image from its configured source. An interactive run can help you configure a missing source; see [Getting an agent image](11-runtimes.md#getting-an-agent-image).

### Refreshing the Dockerfile (`ready --refresh`)

In Default on Docker, use `awman ready --refresh --overlay 'docker()'` only if the audit agent needs [host Docker access](04-security-and-isolation.md#docker-socket-access). This lets the agent modify files outside the workspace. `ready` accepts no other overlay on the command line, except with `--agent aw`, where overlays take part in the [manifest check](#approving-a-manifest). In a named project, `ready --refresh` refuses this grant.

`ready --refresh` opens an interactive session like `exec prompt`, with a setup
review prompt already supplied. You can type, resize the terminal, and cancel
the agent in the same way. In a project tab, it opens the full container
window. After a successful review, awman rebuilds the setup
image; cancellation or an agent failure stops setup without rebuilding, and
`ready`, `init` and `project setup` then exit with a nonzero status. Use
`--headless` for piped output.
Setup reviews select the agent's supported auto/edit mode (Codex uses
`workspace-write` with the `on-request` approval policy). Agents without that mode keep their normal approval
behavior. Every project repository is mounted and listed in the review prompt
so the agent can inspect all required tooling. With project-owned setup,
repositories remain mounted read-only and the project setup folder is writable.
Agents that cannot receive the full project context are refused before launch.

### Preparing images without authentication (`ready --prepare-only`)

Use `awman ready --prepare-only` in CI or before you have logged in. It checks the runtime and definition trust, and builds or imports images. It does not run the host agent check, read or refresh agent credentials, or audit `Dockerfile.dev`. The result says authentication was **not checked**. `--prepare-only` cannot be combined with `--refresh`.

```sh
awman ready --prepare-only
awman ready --prepare-only --build --agent codex
```

`--build` rebuilds images on building runtimes or reacquires them on the builtin runtime. Add `--json` if a script needs the result: it prints one JSON object, implies headless mode, and reports `images_ready` and `authentication` separately. See [Runtimes](11-runtimes.md) for image sources and build behavior.

For `chat`, `exec prompt`, and `exec workflow` flags, use the [command reference](14-command-reference.md). The sections above explain their behavior in context.

---

## Persistent settings, native resume and automation

### Settings profiles

Use `--settings-profile NAME` with `chat`, `exec prompt`, or `exec workflow` to
retain private, sanitized agent settings and conversation history for this
repository and agent. The first launch imports supported settings from your HOME;
later launches use the saved profile. Each execution receives its own writable copy,
and only that copy is mounted into the container — the saved snapshot, manifest and
your real HOME settings stay outside it. Credentials are resolved for each launch
through the usual authentication and `env()` overlay selection and are excluded from
saved snapshots. `aw` is the exception to the import: its profile keeps conversation
history only, and its manifests and plugins are copied from your host on every launch
(see [aw settings profiles and resume](#settings-profiles-and-resume)). Executable hooks, plugins and permissive approval rules are not
imported; a restrictive rule that cannot be preserved causes a refusal rather than
being dropped silently.

A profile name is a name, not a path: lowercase letters, digits, `_` and `-`,
starting with a letter or digit, at most 63 characters. Profiles are scoped to the
repository and provider (OpenCode 1.x and 2.x are separate providers). In a
workflow, steps inherit the command's `--settings-profile`; a step can choose its own
with `settings_profile = "NAME"`. Two parallel steps of the same provider need
different profile names, otherwise the second is refused with
`settings_profile_busy`. ACP launches do not support
profiles.

```sh
awman exec prompt --agent claude --settings-profile review 'Review the parser'
awman agents profile list
awman agents profile close review --agent claude
awman agents profile delete review --agent claude --yes
```

Only one execution can write a profile at a time. A crashed or unfinished execution
leaves it `closing` until awman confirms the container is gone and the snapshot is
safe. `profile close` retries that cleanup against the runtime recorded for the profile, and also removes a container that was created and never started; if sanitizing fails, the previous
consistent snapshot is kept. You do not have to run it after a crash: the next launch with the profile stops and removes whatever the lost run left and then releases the profile by itself. A daemon does the same in the background: at its start for its own commands, and every ten minutes for every profile. Commands that use another profile never wait for this. If awman cannot confirm that the container is gone or who owns it, the profile stays `closing` and its private run data is preserved. That is the case while the runtime is unavailable, and also when awman now uses another runtime endpoint (for example another Docker daemon) than the one that ran the agent. Make that endpoint available again; awman then retries. `profile list`, `close` and `delete` print their result in the terminal; in the TUI it appears in the status log (a failed close as an error), and through the API it is the command's `data` (the same JSON as `--json`) with a failed command status. A failed close exits non-zero. A live execution must be cancelled through its own
command controls. Only an `inactive` profile can be deleted, and deletion removes its
history. awman keeps the current and previous snapshot with no time-based expiry.
`profile list` shows state and counts, never conversation IDs, transcript text or
host paths; `waiting_history_count` in its JSON says how many interrupted runs
[wait for their secrets](#resuming-after-a-crash). See [Configuration](07-configuration.md#agent-settings-profiles) for where
profiles live.

### Resuming a native conversation (`--agent-session`)

`--agent-session ID` (on `chat` and `exec prompt`) passes the provider's own
conversation ID to the agent's native resume option. It is **not** an awman session
ID. It requires `--settings-profile` and looks only inside that profile: there is no
"latest" and no fallback to a new conversation. Give the full ID; for
[aw](#settings-profiles-and-resume) its first 8 or more characters are enough. An unknown ID, an
ID from another profile, or history that was not retained fails before launch
(`native_session_not_found`, or `native_resume_unsupported` for aw).

Resuming starts a new process over the saved provider history; it does not attach to
a running one and never re-sends an unfinished task. If the previous run was
interrupted or its outcome is unknown, resume it with an explicit follow-up prompt
instead of an idle `chat`. OpenCode 2.x keeps its conversations in a database, which
awman does not save: the settings are kept, but resuming is refused with
`native_capability_unavailable`. The same applies to an OpenCode 1.x that uses such a
database. The saved history of OpenCode 1.x and 2.x is not
interchangeable. Native-resume evidence in awman's own tests uses POSIX hosts only.

#### Resuming after a crash

awman records the conversation ID as soon as the agent reports it. If awman or the
daemon is then killed, you can continue with `--agent-session` and an explicit prompt
in a new command on the same machine.

The agent's saved history can contain credentials, so awman redacts it before keeping
it. After a crash it first proves that it knows every secret value the run was given:
it resolves the credentials again and compares them with keyed hashes it stored during
the run. The values themselves are never stored. What happens next depends on the
result:

| After the crash | Result |
|---|---|
| Every credential is still the same | The history is redacted and saved. The conversation can be resumed |
| The run also had [command secrets](04-security-and-isolation.md#api-command-secrets), which only the caller has | The history waits, unpublished, in an owner-only folder. Send the same `secrets` again with the command that resumes the conversation |
| A credential changed or is missing (also a rotated key or an `env()` variable that is no longer set) | The unsaved part of the run is deleted. Resuming that conversation fails with `credentials_changed` |

"Every credential" includes the agent's own login as it was when the run started. If
awman refreshed that login during the run, for example because the token expired, the
value from the start can no longer be resolved after a crash, and that conversation is
refused with `credentials_changed`. A run that ends normally is not affected.

The wait for command secrets ends after 24 hours, when a command resumes the
conversation with different secrets, when the agent's login on the host has been
renewed in the meantime, or with `agents profile close`. The waiting history
is then deleted, and the conversation is refused with `credentials_changed`. A resume
without any secret is refused with the same code, but the history keeps waiting. Until
then other commands can use the profile for other conversations. At most 16 histories
wait in one profile; one more ends the oldest wait.

A running daemon deletes an expired history within about ten minutes, also when nobody
uses the profile or its repository any more. If another command is using the profile at
that moment, it is deleted after that command. Without a running daemon it stays on
disk, readable only by you, until the next daemon start or the next command with a
settings profile in that repository.

Only the process that knows the run's credentials can tell that one has changed. For a
command of the daemon that is the daemon. If another awman, perhaps with a different
environment, comes across the interrupted run first, it saves the history if it can
prove it, and otherwise leaves it waiting in the same way. The answer
`credentials_changed` then comes from the daemon, or from the command that resumes the
conversation, so resume it from the environment that the run had. For a run that you
started in a terminal, only the resuming command decides.

OpenCode 2.x has no resume after a crash, because awman does not save its conversations.

Earlier conversations in the profile stay usable in every case. Do not rotate a
credential or change the environment before you have resumed an interrupted
conversation that you still need.

### Automation (`--automation`)

`--automation` makes awman own the agent's execution so that a program can drive it
and know what happened. It is available on `chat` and `exec prompt`, requires
`--settings-profile`, and does not by itself approve anything, enable headless
mode, plan mode or change mounts.

| Form | Meaning |
|------|---------|
| `--automation` or `--automation=auto` | Prefer the agent's native lifecycle status; fall back automatically to the agent's OSC 7501 status reports |
| `--automation=require_full` | Deliver an automated task only while full native lifecycle status is available |

The optional value must be attached with `=`; `--automation require_full` treats
`require_full` as the next argument, not the value. Omitting the flag disables
automation. `require_full` is an admission-only guarantee: awman checks it
immediately before delivering each automated task, and refuses delivery with
`status_support_insufficient` when only best-effort status exists. It does not
promise that the task will finish or that completion was verified, and a task already
delivered is neither replayed nor retroactively undelivered if status later degrades.
An untested agent version never refuses a strict launch; support is established from the
agent's actual native interfaces. If full status never arrives, the initial task waits
until `agents.automation.startupTimeout`.

- **Idle terminal versus a task.** `chat --automation` (with `--settings-profile`)
  starts an idle agent terminal with no task and requires interactive mode;
  `--headless` is refused. `exec prompt` always needs a non-blank prompt or work
  item, even with `--automation --interactive` — a missing one is a usage error (exit
  2) before any image, profile or container work, with a hint to use
  `chat --automation` for an idle terminal. In interactive mode awman submits the
  initial task once, after readiness, through the same guarded path as later turns;
  headless mode delivers it through the provider's one-shot entrypoint and requires the
  agent's structured native result (OSC status alone is never accepted as success).
- **What you get back.** Command results carry `flags_applied.automation`
  (`auto`, `require_full` or `null`) and an automation record with the execution ID,
  the agent's native conversation ID, the last turn, the status tier reached, whether
  completion was verified, whether output was fully collected and whether cleanup
  finished. The weakest tier observed is the one reported. See
  [API & Remote Mode](09-api-and-remote-mode.md#automation-turns-and-terminals).
- **Completion is verified only after it is durably recorded.** A task is reported complete
  with verified completion only after its result is recorded and its lifecycle events are
  durably written. If recording fails, awman stops the run, cancels the agent, releases
  what it owned, publishes no completion and returns a storage error and a non-zero exit;
  nothing is retried or resent. If the result is recorded but its events could not be
  published ("completion recorded, not yet published"), the daemon publishes them from the
  recorded result when it reconciles (restart the daemon if it does not); never resubmit the
  task to repair publication. A result over 8 MiB is reported as `result_too_large` with no
  final message and no verified completion. After a restart, committed answers stay available;
  interrupted work that was never acknowledged is `delivery_unknown`, and acknowledged but
  unsettled work is `execution_lost`. Continuing requires a new execution (with
  `--agent-session`), never an automatic replay. Profile export and cleanup are confirmed
  separately: an unconfirmed or abandoned cleanup is not upgraded to success on restart.
- **Timeouts.** `agents.automation.startupTimeout` (default `120s`),
  `cancelTimeout` (`20s`) and `outputDrainTimeout` (`5s`, at most the cancel
  timeout) are set through [configuration](07-configuration.md#automation-timeouts)
  or `--set`; there are no timeout flags. Ordinary turns have no time limit.
- **Inactivity is advisory.** `agents.stuckTimeout` only reports a quiet agent as stuck
  after its first output; it never ends an automation launch.

### Credentials during long sessions

awman resolves credentials for each execution and, for agents whose credential
can be refreshed (currently Claude's Keychain-backed OAuth token),
keeps refreshing it while the agent runs; see
[Configuration](07-configuration.md#control-credential-refresh-agentsauthrefresh). Replacing a credential
in a running agent, and restarting an agent to pick up a new one, are **not currently
offered**: the status endpoint does not advertise them and a request is refused without
stopping the agent. When a run's credential can no longer be refreshed, start a new
execution — with `--settings-profile` and `--agent-session` it can continue the same
native conversation. Credential values never appear in profile snapshots, results, logs
or events.

---

[← Using the TUI](02-using-the-tui.md) · [Next: Security & Isolation →](04-security-and-isolation.md)
