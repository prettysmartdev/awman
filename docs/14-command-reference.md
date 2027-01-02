# Command Reference

Generated from `CommandCatalogue` (`src/command/dispatch/catalogue/`) — do not hand-edit. Every command, flag, and argument awman accepts is listed here exactly as the catalogue defines it.

---

## Global flags

Accepted by every command, anywhere before `--`, from the CLI, the TUI command box and API `args`.

| Flag | Kind | Default | Implies | Conflicts | Frontends | Help |
|---|---|---|---|---|---|---|
| `--set` | string (repeatable) | [] | — | — | CLI, TUI, API | Override a config key for this invocation: --set key=value (repeatable). Beats config files and AWMAN_* variables. `awman config show` lists the keys. |
| `--remote` | string (optional) | — | — | — | CLI, TUI, API | Named remote target from remote.targets. |

---

## `awman attach`

Watch, or step into, a running agent's terminal.

Opens a terminal the daemon serves. `term_…` opens that terminal; `cmd_…` opens the command's current terminal, or with --step that step's; `task_…` opens the squad task's running terminal. Ctrl-C detaches without stopping the agent.

Available via: CLI, TUI

Runs without a working agent runtime — reachable even when the configured runtime cannot be started on this host.

| Argument | Kind | Required | Help |
|---|---|---|---|
| `id` | string | yes | Terminal (term_…), command (cmd_…) or squad task (task_…) id. |

| Flag | Kind | Default | Implies | Conflicts | Frontends | Help |
|---|---|---|---|---|---|---|
| `--step` | string | — | — | — | CLI, TUI | With a command id: the step whose terminal to open. |
| `--read-only` | bool | false | — | — | CLI, TUI | Never send input or resize; watch only. |
| `--annotation` | string (repeatable) | [] | — | — | CLI, TUI | Integration metadata on this view, k=v (repeatable). |

---

## `awman init`

Initialize the current Git repo for use with awman. API init creates a default Dockerfile.dev when missing and never overwrites an existing one.

Available via: CLI, TUI, API

| Flag | Kind | Default | Implies | Conflicts | Frontends | Help |
|---|---|---|---|---|---|---|
| `--agent` | string | `claude` | — | — | CLI, TUI, API | Code agent to install in the Dockerfile.dev container: claude, codex, opencode, opencode-v2, cursor, copilot, cline, antigravity, aw, or the name of a custom agent defined in .awman/agents/ or ~/.awman/agents/. |
| `--aspec` | bool | false | — | — | CLI, TUI, API | Download aspec templates to the current project. |
| `--project` | string | — | — | — | CLI | Run in this named project (name or ID), as a session opened in that project would. Local owner only; an unknown or unapproved project is an error. |

---

## `awman ready`

Check Docker daemon, verify Dockerfile.dev, build image, and report status.

Available via: CLI, TUI, API

| Flag | Kind | Default | Implies | Conflicts | Frontends | Help |
|---|---|---|---|---|---|---|
| `--refresh` | bool | false | — | — | CLI, TUI, API | Run the Dockerfile agent audit (skipped by default). |
| `--build` | bool | false | — | — | CLI, TUI, API | Force rebuild the dev container image from Dockerfile.dev. |
| `--no-cache` | bool | false | — | — | CLI, TUI, API | Skip the build cache when a build is scheduled, and on the builtin runtime also force a fresh image import. |
| `-n, --headless` | bool | false | — | — | CLI, TUI, API | Run the agent headless (print mode) instead of interactive mode. |
| `--json` | bool | false | `--headless` | — | CLI, TUI, API | Suppress human output and print structured JSON. Implies --headless. |
| `--agent` | string (optional) | — | — | — | CLI, TUI, API | Agent to check and build (overrides .awman/config.json). Reviews and approves a custom agent definition that needs approval. |
| `--prepare-only` | bool | false | — | `--refresh` | CLI, TUI, API | Prepare images only: skip the host agent check, credential refresh and agent audit. Authentication is reported as not checked. |
| `-o, --overlay` | string (repeatable) | [] | — | — | CLI, TUI, API | 'docker()' grants the audit agent host Docker access in Default. With --agent aw, any overlay of a launch: the manifest check uses it. Repeatable. |
| `--agent-flag` | string (repeatable) | [] | — | — | CLI, TUI, API | With --agent aw: the launch's extra agent arguments, for the manifest check. Repeatable (pass as --agent-flag=--verbose). |
| `--branch` | string (optional) | — | — | `--pr`, `--worktree` | CLI, TUI | With --agent aw: check the manifest in the worktree for this branch. |
| `--pr` | string (optional) | — | — | `--branch`, `--worktree` | CLI, TUI | With --agent aw: check the manifest in the worktree for this GitHub pull request. |
| `--worktree` | string (optional) | — | — | `--branch`, `--pr` | CLI, TUI | With --agent aw: check the manifest in this existing worktree. |
| `--project` | string | — | — | — | CLI | Run in this named project (name or ID), as a session opened in that project would. Local owner only; an unknown or unapproved project is an error. |

---

## `awman chat`

Start a freeform chat session with the configured agent in a container.

Available via: CLI, TUI, API (local owner only; requires --automation, --settings-profile and interactive mode)

| Flag | Kind | Default | Implies | Conflicts | Frontends | Help |
|---|---|---|---|---|---|---|
| `-n, --headless` | bool | false | — | — | CLI, TUI, API | Run the agent headless (print mode). |
| `--plan` | bool | false | — | `--yolo`, `--auto` | CLI, TUI, API | Start the agent in its native plan (or read-only) mode. Does not change workspace mounts. |
| `--yolo` | bool | false | — | `--plan` | CLI, TUI, API | Enable fully autonomous mode. |
| `--auto` | bool | false | — | `--plan` | CLI, TUI, API | Enable auto permission mode. |
| `--agent` | string (optional) | — | — | — | CLI, TUI, API | Agent to use (overrides .awman/config.json). |
| `--model` | string (optional) | — | — | — | CLI, TUI, API | Override the model used by the launched agent. |
| `-o, --overlay` | string (repeatable) | [] | — | — | CLI, TUI, API | Mount a directory or context(repo@<key>[:ro\|rw]) into the agent container. Repeatable. |
| `--agent-flag` | string (repeatable) | [] | — | — | CLI, TUI, API | Repeatable extra argument for the agent command, replacing its agents.flags entry (pass as --agent-flag=--verbose). |
| `--branch` | string (optional) | — | — | `--pr`, `--worktree` | CLI, TUI | Run in a worktree for this branch. |
| `--pr` | string (optional) | — | — | `--branch`, `--worktree` | CLI, TUI | Run in a worktree for this GitHub pull request. |
| `--worktree` | string (optional) | — | — | `--branch`, `--pr` | CLI, TUI | Reuse an existing named or path-based Git worktree. |
| `--read-only-workspace` | bool | false | — | — | CLI, TUI, API | Mount the workspace read-only; the agent can write only to /awman/output, mounted contexts and /tmp. |
| `--settings-profile` | string (optional) | — | — | — | CLI, TUI, API | Use a named private settings/history profile for the agent in this repository ([a-z0-9][a-z0-9_-]{0,62}; a name, not a path). |
| `--agent-session` | string (optional) | — | — | — | CLI, TUI, API | Resume this exact agent-owned conversation id from the selected settings profile (requires --settings-profile; not an awman session id). |
| `--automation` | enum, optional (`=value` only; bare = `auto`): auto, require_full | — | — | — | CLI, TUI, API | Own the agent's turn lifecycle and report status assurance: --automation (auto) or --automation=require_full (requires --settings-profile). |
| `--project` | string | — | — | — | CLI | Run in this named project (name or ID), as a session opened in that project would. Local owner only; an unknown or unapproved project is an error. |

---

## `awman agents`

Inspect and manage running code agents.

Available via: CLI, TUI

### `awman agents status`

Show the status of running code agents.

Available via: CLI, TUI, API

| Flag | Kind | Default | Implies | Conflicts | Frontends | Help |
|---|---|---|---|---|---|---|
| `--watch` | bool | false | — | `--json` | CLI, TUI | Keep refreshing the dashboard until interrupted. |
| `--json` | bool | false | — | `--watch` | CLI, TUI, API | Emit JSON output. |

### `awman agents list`

Alias: `ps`, `ls`

List running code agents.

Available via: CLI, TUI, API

| Flag | Kind | Default | Implies | Conflicts | Frontends | Help |
|---|---|---|---|---|---|---|
| `-a, --all` | bool | false | — | — | CLI, TUI, API | Include stopped agents that are still eligible for cleanup. |
| `-q, --quiet` | bool | false | — | `--json` | CLI, TUI, API | Print only agent IDs. |
| `--json` | bool | false | — | `--quiet` | CLI, TUI, API | Emit JSON output. |
| `--no-trunc` | bool | false | — | — | CLI, TUI, API | Do not truncate IDs, names or image names. |

### `awman agents detail`

Alias: `inspect`

Show details for an agent.

Available via: CLI, TUI, API

| Argument | Kind | Required | Help |
|---|---|---|---|
| `id` | string | yes | Agent ID, unique ID prefix, or name. |

| Flag | Kind | Default | Implies | Conflicts | Frontends | Help |
|---|---|---|---|---|---|---|
| `--json` | bool | false | — | — | CLI, TUI, API | Emit JSON output. |

### `awman agents kill`

Alias: `rm`

Stop and remove a running agent.

Available via: CLI, TUI, API

| Argument | Kind | Required | Help |
|---|---|---|---|
| `id` | string | yes | Agent ID, unique ID prefix, or name. |

| Flag | Kind | Default | Implies | Conflicts | Frontends | Help |
|---|---|---|---|---|---|---|
| `--json` | bool | false | — | — | CLI, TUI, API | Emit JSON output. |
| `-y, --yes` | bool | false | — | — | CLI, TUI, API | Skip the confirmation prompt (for scripting). |

### `awman agents profile`

Manage named agent settings profiles for this repository.

Available via: CLI, TUI

Runs without a working agent runtime — reachable even when the configured runtime cannot be started on this host.

#### `awman agents profile list`

List settings profiles and their state (active, inactive or closing).

Available via: CLI, TUI, API (local owner only)

Runs without a working agent runtime — reachable even when the configured runtime cannot be started on this host.

| Flag | Kind | Default | Implies | Conflicts | Frontends | Help |
|---|---|---|---|---|---|---|
| `--agent` | string (optional) | — | — | — | CLI, TUI, API | Only list profiles of this agent. |
| `--json` | bool | false | — | — | CLI, TUI, API | Emit JSON output. |

#### `awman agents profile delete`

Delete an inactive settings profile and its retained history.

Available via: CLI, TUI, API (local owner only)

Runs without a working agent runtime — reachable even when the configured runtime cannot be started on this host.

| Argument | Kind | Required | Help |
|---|---|---|---|
| `name` | string | yes | Settings profile name ([a-z0-9][a-z0-9_-]{0,62}); a name, not a path. |

| Flag | Kind | Default | Implies | Conflicts | Frontends | Help |
|---|---|---|---|---|---|---|
| `--agent` | string | — | — | — | CLI, TUI, API | Agent the profile belongs to. |
| `--yes` | bool | false | — | — | CLI, TUI, API | Confirm the deletion; required. |
| `--json` | bool | false | — | — | CLI, TUI, API | Emit JSON output. |

#### `awman agents profile close`

Finish closing a settings profile whose agent has ended, so it can be reused or deleted.

Available via: CLI, TUI, API (local owner only)

Runs without a working agent runtime — reachable even when the configured runtime cannot be started on this host.

| Argument | Kind | Required | Help |
|---|---|---|---|
| `name` | string | yes | Settings profile name ([a-z0-9][a-z0-9_-]{0,62}); a name, not a path. |

| Flag | Kind | Default | Implies | Conflicts | Frontends | Help |
|---|---|---|---|---|---|---|
| `--agent` | string | — | — | — | CLI, TUI, API | Agent the profile belongs to. |
| `--json` | bool | false | — | — | CLI, TUI, API | Emit JSON output. |

---

## `awman config`

Show, get, set and unset configuration keys (bare `config` is `config show`).

Available via: CLI, TUI

Runs without a working agent runtime — reachable even when the configured runtime cannot be started on this host.

| Flag | Kind | Default | Implies | Conflicts | Frontends | Help |
|---|---|---|---|---|---|---|
| `--json` | bool | false | — | — | CLI, TUI, API | Print the result as JSON. |
| `--project` | string (optional) | — | — | — | CLI, TUI, API | Use the named project's configuration. |

### `awman config show`

Show every key: its global, repo and effective value, where the effective value comes from, and its type.

Available via: CLI, TUI

Runs without a working agent runtime — reachable even when the configured runtime cannot be started on this host.

| Flag | Kind | Default | Implies | Conflicts | Frontends | Help |
|---|---|---|---|---|---|---|
| `--json` | bool | false | — | — | CLI, TUI, API | Print the result as JSON. |
| `--project` | string (optional) | — | — | — | CLI, TUI, API | Use the named project's configuration. |

### `awman config get`

Show one key's global, repo and effective value and where it comes from.

Available via: CLI, TUI

Runs without a working agent runtime — reachable even when the configured runtime cannot be started on this host.

| Argument | Kind | Required | Help |
|---|---|---|---|
| `key` | string | yes | Config key, as a dotted path (e.g. agents.stuckTimeout). |

| Flag | Kind | Default | Implies | Conflicts | Frontends | Help |
|---|---|---|---|---|---|---|
| `--json` | bool | false | — | — | CLI, TUI, API | Print the result as JSON. |
| `--project` | string (optional) | — | — | — | CLI, TUI, API | Use the named project's configuration. |

### `awman config set`

Set a key in a config file. The key's scope picks the file unless --global, --repo or --task names one; the file written is printed.

Values are parsed by the key's type: lists are comma-separated, maps are k=v,k2=v2, durations look like 30s or 15m, sizes like 4GiB. Global-scope keys go to the global file; repo- and task-scope keys go to the repo file inside a Git repository and to the global file outside one. Use `config unset` to remove a key.

Available via: CLI, TUI

Runs without a working agent runtime — reachable even when the configured runtime cannot be started on this host.

| Argument | Kind | Required | Help |
|---|---|---|---|
| `key` | string | yes | Config key, as a dotted path (e.g. agents.stuckTimeout). |
| `value` | string | yes | New value, parsed by the key's type. |

| Flag | Kind | Default | Implies | Conflicts | Frontends | Help |
|---|---|---|---|---|---|---|
| `--project` | string (optional) | — | — | — | CLI, TUI, API | Use the named project's configuration. |
| `--global` | bool | false | — | `--repo`, `--task`, `--project` | CLI, TUI, API | Write the global config file. |
| `--repo` | bool | false | — | `--global`, `--task`, `--project` | CLI, TUI, API | Write this repository's config file (.awman/config.json). |
| `--task` | string (optional) | — | — | `--global`, `--repo`, `--project` | CLI, TUI, API | Write the config file of the named squad task (task-scope keys only). |

### `awman config unset`

Remove a key (or a whole named map entry) from a config file. Picks the file like `config set`; the file written is printed.

Available via: CLI, TUI

Runs without a working agent runtime — reachable even when the configured runtime cannot be started on this host.

| Argument | Kind | Required | Help |
|---|---|---|---|
| `key` | string | yes | Config key, as a dotted path (e.g. agents.stuckTimeout). |

| Flag | Kind | Default | Implies | Conflicts | Frontends | Help |
|---|---|---|---|---|---|---|
| `--project` | string (optional) | — | — | — | CLI, TUI, API | Use the named project's configuration. |
| `--global` | bool | false | — | `--repo`, `--task`, `--project` | CLI, TUI, API | Write the global config file. |
| `--repo` | bool | false | — | `--global`, `--task`, `--project` | CLI, TUI, API | Write this repository's config file (.awman/config.json). |
| `--task` | string (optional) | — | — | `--global`, `--repo`, `--project` | CLI, TUI, API | Write the config file of the named squad task (task-scope keys only). |

---

## `awman exec`

Run a one-shot command: inject a prompt or run a workflow without a work item.

Available via: CLI, TUI

### `awman exec prompt`

Send a one-shot prompt to the agent.

Available via: CLI, TUI, API

| Argument | Kind | Required | Help |
|---|---|---|---|
| `prompt` | trailing args | no | The prompt text to send to the agent. |

| Flag | Kind | Default | Implies | Conflicts | Frontends | Help |
|---|---|---|---|---|---|---|
| `-n, --headless` | bool | false | — | — | CLI, TUI, API | Run the agent headless (print mode). |
| `--plan` | bool | false | — | `--yolo`, `--auto` | CLI, TUI, API | Start the agent in its native plan (or read-only) mode. Does not change workspace mounts. |
| `--yolo` | bool | false | — | `--plan` | CLI, TUI, API | Enable fully autonomous mode. |
| `--auto` | bool | false | — | `--plan` | CLI, TUI, API | Enable auto permission mode. |
| `--agent` | string (optional) | — | — | — | CLI, TUI, API | Agent to use (overrides .awman/config.json). |
| `--model` | string (optional) | — | — | — | CLI, TUI, API | Override the model used by the launched agent. |
| `-o, --overlay` | string (repeatable) | [] | — | — | CLI, TUI, API | Mount a directory or context(repo@<key>[:ro\|rw]) into the agent container. Repeatable. |
| `--agent-flag` | string (repeatable) | [] | — | — | CLI, TUI, API | Repeatable extra argument for the agent command, replacing its agents.flags entry (pass as --agent-flag=--verbose). |
| `-w, --work-item` | string (optional) | — | — | — | CLI, TUI, API | Work item to use. A bare value (42, 0042, WI-42, ENG-123, PROJ-123) is looked up in the configured workItems.source. Explicit forms ignore that setting: local:<N>, a path to a local .md file, github:<N> or #<N> (issue on origin), owner/repo#<N>, a GitHub issue URL, linear:<TEAM>-<N>, linear:<issue-uuid>, https://linear.app/<workspace>/issue/<TEAM>-<N>, http:<provider>:<id>, or a URL under a configured workItems.providers baseUrl. In a named-project workflow, unscoped values +     search all project sources; use repo:<slug>:<reference> or project:<reference> to select one source. |
| `--interactive` | bool | false | — | `--headless` | CLI, TUI, API | Run the agent interactively in a terminal (PTY). Overrides a daemon worker's headless default where the worker allows it. |
| `--branch` | string (optional) | — | — | `--pr`, `--worktree` | CLI, TUI | Run in a worktree for this branch. |
| `--pr` | string (optional) | — | — | `--branch`, `--worktree` | CLI, TUI | Run in a worktree for this GitHub pull request. |
| `--worktree` | string (optional) | — | — | `--branch`, `--pr` | CLI, TUI | Reuse an existing named or path-based Git worktree. |
| `--read-only-workspace` | bool | false | — | — | CLI, TUI, API | Mount the workspace read-only; the agent can write only to /awman/output, mounted contexts and /tmp. |
| `--settings-profile` | string (optional) | — | — | — | CLI, TUI, API | Use a named private settings/history profile for the agent in this repository ([a-z0-9][a-z0-9_-]{0,62}; a name, not a path). |
| `--agent-session` | string (optional) | — | — | — | CLI, TUI, API | Resume this exact agent-owned conversation id from the selected settings profile (requires --settings-profile; not an awman session id). |
| `--automation` | enum, optional (`=value` only; bare = `auto`): auto, require_full | — | — | — | CLI, TUI, API | Own the agent's turn lifecycle and report status assurance: --automation (auto) or --automation=require_full (requires --settings-profile). |
| `--prerequisite-identity` | string (optional) | — | — | — | CLI, TUI, API | Git identity for commit_changes and every agent container: host (your global git identity), "Name <email>", or deny. Never granted by --yes. |
| `--project` | string | — | — | — | CLI | Run in this named project (name or ID), as a session opened in that project would. Local owner only; an unknown or unapproved project is an error. |

### `awman exec workflow`

Alias: `wf`

Run a workflow file without requiring a work item number.

Available via: CLI, TUI, API

| Argument | Kind | Required | Help |
|---|---|---|---|
| `workflow` | path | no | Path to the workflow file (omit with --dynamic). |

| Flag | Kind | Default | Implies | Conflicts | Frontends | Help |
|---|---|---|---|---|---|---|
| `-w, --work-item` | string (optional) | — | — | — | CLI, TUI, API | Work item to use. A bare value (42, 0042, WI-42, ENG-123, PROJ-123) is looked up in the configured workItems.source. Explicit forms ignore that setting: local:<N>, a path to a local .md file, github:<N> or #<N> (issue on origin), owner/repo#<N>, a GitHub issue URL, linear:<TEAM>-<N>, linear:<issue-uuid>, https://linear.app/<workspace>/issue/<TEAM>-<N>, http:<provider>:<id>, or a URL under a configured workItems.providers baseUrl. In a named-project workflow, unscoped values +     search all project sources; use repo:<slug>:<reference> or project:<reference> to select one source. |
| `-n, --headless` | bool | false | — | — | CLI, TUI, API | Run the agent headless (print mode). |
| `--plan` | bool | false | — | `--yolo`, `--auto` | CLI, TUI, API | Start the agent in its native plan (or read-only) mode. Does not change workspace mounts. |
| `--interactive` | bool | false | — | `--headless` | CLI, TUI, API | Run the agent interactively in a terminal (PTY). Overrides a daemon worker's headless default where the worker allows it. |
| `--worktree` | bool | false | — | — | CLI, TUI, API | Run in an isolated Git worktree under ~/.awman/worktrees/. |
| `--yolo` | bool | false | `--worktree` | `--plan` | CLI, TUI, API | Enable fully autonomous mode. Implies --worktree. |
| `--auto` | bool | false | `--worktree` | `--plan` | CLI, TUI, API | Enable auto permission mode. Implies --worktree. |
| `--agent` | string (optional) | — | — | — | CLI, TUI, API | Agent to use. |
| `--model` | string (optional) | — | — | — | CLI, TUI, API | Override the model used by the launched agent. |
| `-o, --overlay` | string (repeatable) | [] | — | — | CLI, TUI, API | Mount a directory or context(repo@<key>[:ro\|rw]) into the agent container. Repeatable. |
| `--agent-flag` | string (repeatable) | [] | — | — | CLI, TUI, API | Repeatable extra argument for the agent command, replacing its agents.flags entry (pass as --agent-flag=--verbose). |
| `--dynamic` | bool | false | — | — | CLI, TUI, API | Have a leader agent design and run a workflow for --work-item. Implies --yolo, --worktree, and context(workflow); the positional workflow path must be omitted. |
| `--leader` | string (optional) | — | — | — | CLI, TUI, API | Agent and model for the dynamic leader, as agent::model (e.g. claude::claude-opus-4-8). Only valid with --dynamic. |
| `--on-dirty-merge-target` | enum: ask, commit, stash, fail | — | — | — | CLI, TUI, API | What to do when the merge target has uncommitted changes before a worktree branch is merged back. |
| `--on-merge-failure` | enum: ask, agent, keep | — | — | — | CLI, TUI, API | What to do when merging a worktree branch back fails: ask, launch a fix agent, or keep the worktree. |
| `--on-existing-worktree` | enum: ask, resume, recreate, fail | — | — | — | CLI, TUI, API | What to do when the worktree for this run already exists: ask, resume it, recreate it (deletes the worktree, its branch and that branch's commits), or fail. |
| `--prerequisite-identity` | string (optional) | — | — | — | CLI, TUI, API | Git identity for commit_changes and every agent container: host (your global git identity), "Name <email>", or deny. Never granted by --yes. |
| `--prerequisite-ssh` | string (optional) | — | — | — | CLI, TUI, API | SSH key for push_branch: a key path under ~/.ssh (mounted read-only), all (the whole ~/.ssh), or deny. Never granted by --yes. |
| `--prerequisite-token` | string (optional) | — | — | — | CLI, TUI, API | GitHub token for create_pull_request, an HTTPS push_branch and poll_ci: env:NAME, acquire (the configured token command), or deny. Never granted by --yes. |
| `--prerequisite-unresolved` | enum: warn, fail | — | — | — | CLI, TUI, API | What an unsatisfied workflow prerequisite does: warn and continue, or fail before any container starts. |
| `--check-prerequisites` | bool | false | — | — | CLI, TUI, API | Run only the workflow prerequisite checks, print the report and exit 0 when all checks are satisfied or 1 when any check is missing, needs consent or is unknown. |
| `--json` | bool | false | `--headless` | — | CLI, TUI, API | Print the workflow outcome and prerequisite report as JSON. |
| `--read-only-workspace` | bool | false | — | — | CLI, TUI, API | Mount the workspace read-only; the agent can write only to /awman/output, mounted contexts and /tmp. |
| `--settings-profile` | string (optional) | — | — | — | CLI, TUI, API | Use a named private settings/history profile for the agent in this repository ([a-z0-9][a-z0-9_-]{0,62}; a name, not a path). |
| `--project` | string | — | — | — | CLI | Run in this named project (name or ID), as a session opened in that project would. Local owner only; an unknown or unapproved project is an error. |

---

## `awman daemon`

Run and control the awman daemon (squad, worker and engine features).

One daemon serves every enabled feature. Turn features on and off with `awman config set daemon.features.<name>.enabled true\|false`.

Available via: CLI, TUI

Runs without a working agent runtime — reachable even when the configured runtime cannot be started on this host.

### `awman daemon start`

Start the daemon in the foreground (Ctrl-C stops it).

Refuses when no feature is enabled. With --background the daemon runs under the OS service manager (systemd user unit awman-daemon, launchd label io.awman.daemon).

Available via: CLI, TUI

Runs without a working agent runtime — reachable even when the configured runtime cannot be started on this host.

| Flag | Kind | Default | Implies | Conflicts | Frontends | Help |
|---|---|---|---|---|---|---|
| `--background` | bool | false | — | — | CLI, TUI, API | Run the daemon in the background under the OS service manager. |

### `awman daemon stop`

Stop the daemon; running work drains first.

Available via: CLI, TUI

Runs without a working agent runtime — reachable even when the configured runtime cannot be started on this host.

| Flag | Kind | Default | Implies | Conflicts | Frontends | Help |
|---|---|---|---|---|---|---|
| `--now` | bool | false | — | — | CLI, TUI, API | Cancel running jobs of every feature before stopping instead of letting them finish. |

### `awman daemon status`

Show the daemon's features, listeners and capacity.

Available via: CLI, TUI

Runs without a working agent runtime — reachable even when the configured runtime cannot be started on this host.

| Flag | Kind | Default | Implies | Conflicts | Frontends | Help |
|---|---|---|---|---|---|---|
| `--json` | bool | false | — | — | CLI, TUI, API | Print GET /v1/status as JSON. |

### `awman daemon logs`

Print the daemon log.

Available via: CLI, TUI

Runs without a working agent runtime — reachable even when the configured runtime cannot be started on this host.

| Flag | Kind | Default | Implies | Conflicts | Frontends | Help |
|---|---|---|---|---|---|---|
| `-f, --follow` | bool | false | — | — | CLI, TUI, API | Keep printing new lines until Ctrl-C. |

### `awman daemon api`

Call the daemon API over the owner-only local socket or named pipe.

Use an action with key=value arguments, --list to list actions with their routes, or --raw METHOD /v1/path with optional --data JSON, @file, or - for stdin.

Available via: CLI, TUI

Runs without a working agent runtime — reachable even when the configured runtime cannot be started on this host.

| Argument | Kind | Required | Help |
|---|---|---|---|
| `action` | string (optional) | no | Action name, or /v1/path with --raw. |
| `args` | trailing args | no | Action arguments as key=value. |

| Flag | Kind | Default | Implies | Conflicts | Frontends | Help |
|---|---|---|---|---|---|---|
| `--list` | bool | false | — | `--raw`, `--data` | CLI, TUI, API | List every action with its arguments and route. |
| `--raw` | string (optional) | — | — | `--list` | CLI, TUI, API | HTTP method for a raw /v1/path request. |
| `--data` | string (optional) | — | — | `--list` | CLI, TUI, API | JSON body, @file, or - for stdin (requires --raw). |
| `--json` | bool | false | — | — | CLI, TUI, API | Print the response body as JSON. |

---

## `awman squad`

Manage squad tasks (served by the daemon's squad feature).

Available via: CLI, TUI

| Flag | Kind | Default | Implies | Conflicts | Frontends | Help |
|---|---|---|---|---|---|---|
| `-n, --headless` | bool | false | — | — | CLI, TUI | Print the squad status summary instead of opening the TUI. |
| `--json` | bool | false | `--headless` | — | CLI, TUI, API | Emit JSON output. |

### `awman squad add`

Create a squad task.

Available via: CLI, TUI, API

| Flag | Kind | Default | Implies | Conflicts | Frontends | Help |
|---|---|---|---|---|---|---|
| `--name` | string | — | — | — | CLI, TUI, API | Task slug. |
| `--description` | string | — | — | — | CLI, TUI, API | Task description. |
| `--repo` | path | — | — | — | CLI, TUI, API | Legacy synonym for `--workspace <path>`; ignored when `--workspace` is given. |
| `--interval` | string | `6h` | — | — | CLI, TUI, API | Evaluation interval (for example 6h). |
| `--agent` | string | — | — | — | CLI, TUI, API | Task-specific leader agent. |
| `--model` | string | — | — | — | CLI, TUI, API | Task-specific leader model. |
| `--workspace` | string | — | — | — | CLI, TUI, API | Task workspace: `default` for the durable per-task workspace, or a folder/repo path. Defaults to `default`. |
| `-o, --overlay` | string (repeatable) | [] | — | — | CLI, TUI, API | Overlay the task's containers get: dir()/ssh()/env()/skill(). Repeatable. |
| `--mount-scope` | enum: cwd, gitroot | `gitroot` | — | — | CLI, TUI, API | Repository scope mounted for scheduled runs (custom git-repo workspaces only). |
| `--agent-models` | string (repeatable) | [] | — | — | CLI, TUI, API | Agents and models this task may use: <agent>=<model>[,<model>...]. Repeatable. |
| `--interview` | bool | false | — | `--headless` | CLI, TUI | Collect task fields interactively. |
| `-n, --headless` | bool | false | — | `--interview` | CLI, TUI | Never prompt: refuse anything needing a confirmation instead of asking. |
| `--prerequisite-identity` | string (optional) | — | — | — | CLI, TUI, API | Git identity for commit_changes and every agent container: host (your global git identity), "Name <email>", or deny. Never granted by --yes. |
| `--prerequisite-ssh` | string (optional) | — | — | — | CLI, TUI, API | SSH key for push_branch: a key path under ~/.ssh (mounted read-only), all (the whole ~/.ssh), or deny. Never granted by --yes. |
| `--prerequisite-token` | string (optional) | — | — | — | CLI, TUI, API | GitHub token for create_pull_request, an HTTPS push_branch and poll_ci: env:NAME, acquire (the configured token command), or deny. Never granted by --yes. |
| `--prerequisite-unresolved` | enum: warn, fail | — | — | — | CLI, TUI, API | What an unsatisfied workflow prerequisite does: warn and continue, or fail before any container starts. |

### `awman squad edit`

Edit an existing squad task.

Change a task's description, schedule, leader agent/model, overlays, or agent pool. A task's name, workspace and mount scope are fixed at creation and cannot be edited; changing those means creating a new task. Every flag is optional, but at least one must be given unless --interview is used.

Available via: CLI, TUI, API

| Argument | Kind | Required | Help |
|---|---|---|---|
| `name` | string | yes | Task name or full task ID. |

| Flag | Kind | Default | Implies | Conflicts | Frontends | Help |
|---|---|---|---|---|---|---|
| `--description` | string | — | — | — | CLI, TUI, API | Replace the task description. |
| `--interval` | string | — | — | — | CLI, TUI, API | Replace the evaluation interval (for example 6h). |
| `--agent` | string | — | — | `--clear-agent` | CLI, TUI, API | Replace the task-specific leader agent. |
| `--clear-agent` | bool | false | — | `--agent` | CLI, TUI, API | Drop the task's own leader agent, falling back to the squad default. |
| `--model` | string | — | — | `--clear-model` | CLI, TUI, API | Replace the task-specific leader model. |
| `--clear-model` | bool | false | — | `--model` | CLI, TUI, API | Drop the task's own leader model, falling back to the squad default. |
| `-o, --overlay` | string (repeatable) | [] | — | `--clear-overlays` | CLI, TUI, API | Replace the task's overlays: dir()/ssh()/env()/skill(). Repeatable. |
| `--clear-overlays` | bool | false | — | `--overlay` | CLI, TUI, API | Remove every overlay from the task. |
| `--agent-models` | string (repeatable) | [] | — | — | CLI, TUI, API | Agents and models this task may use: <agent>=<model>[,<model>...]. Repeatable. |
| `--clear-agent-models` | bool | false | — | `--agent-models` | CLI, TUI, API | Remove the task's own agent pool, inheriting the global squad settings. |
| `--interview` | bool | false | — | `--headless` | CLI, TUI | Collect the edited fields interactively, prefilled with the current values. |
| `-n, --headless` | bool | false | — | `--interview` | CLI, TUI | Never prompt: refuse anything needing a confirmation instead of asking. |
| `--prerequisite-identity` | string (optional) | — | — | — | CLI, TUI, API | Git identity for commit_changes and every agent container: host (your global git identity), "Name <email>", or deny. Never granted by --yes. |
| `--prerequisite-ssh` | string (optional) | — | — | — | CLI, TUI, API | SSH key for push_branch: a key path under ~/.ssh (mounted read-only), all (the whole ~/.ssh), or deny. Never granted by --yes. |
| `--prerequisite-token` | string (optional) | — | — | — | CLI, TUI, API | GitHub token for create_pull_request, an HTTPS push_branch and poll_ci: env:NAME, acquire (the configured token command), or deny. Never granted by --yes. |
| `--prerequisite-unresolved` | enum: warn, fail | — | — | — | CLI, TUI, API | What an unsatisfied workflow prerequisite does: warn and continue, or fail before any container starts. |

### `awman squad list`

List squad tasks.

Available via: CLI, TUI, API

| Flag | Kind | Default | Implies | Conflicts | Frontends | Help |
|---|---|---|---|---|---|---|
| `--json` | bool | false | — | — | CLI, TUI, API | Emit JSON output. |

### `awman squad show`

Show a squad task.

Available via: CLI, TUI, API

| Argument | Kind | Required | Help |
|---|---|---|---|
| `name` | string | yes | Task name. |

| Flag | Kind | Default | Implies | Conflicts | Frontends | Help |
|---|---|---|---|---|---|---|
| `--json` | bool | false | — | — | CLI, TUI, API | Emit JSON output. |

### `awman squad remove`

Remove a squad task.

Available via: CLI, TUI, API

| Argument | Kind | Required | Help |
|---|---|---|---|
| `name` | string | yes | Task name. |

| Flag | Kind | Default | Implies | Conflicts | Frontends | Help |
|---|---|---|---|---|---|---|
| `-y, --yes` | bool | false | — | — | CLI, TUI | Do not prompt for confirmation. |

### `awman squad pause`

Pause a squad task.

Available via: CLI, TUI, API

| Argument | Kind | Required | Help |
|---|---|---|---|
| `name` | string | yes | Task name. |

### `awman squad resume`

Resume a squad task.

Available via: CLI, TUI, API

| Argument | Kind | Required | Help |
|---|---|---|---|
| `name` | string | yes | Task name. |

### `awman squad trigger`

Evaluate a squad task now, ignoring its schedule.

Ask the squad daemon to evaluate a task on its next scheduler tick, whatever its interval says and whatever backoff is outstanding. The task's interval is not changed: the trigger fires exactly one evaluation, after which the task returns to its normal schedule. A paused task is refused — resume it first.

Available via: CLI, TUI, API

| Argument | Kind | Required | Help |
|---|---|---|---|
| `name` | string | yes | Task name. |

### `awman squad cancel`

Cancel a squad task's in-progress run.

Stop the run a squad task is executing right now: its evaluation is abandoned, every agent container it started is stopped, and the run is recorded as canceled in the task's history. The task keeps its schedule and is evaluated again when next due. Fails when the task has no run in progress.

Available via: CLI, TUI, API

| Argument | Kind | Required | Help |
|---|---|---|---|
| `name` | string | yes | Task name. |

### `awman squad attach`

Attach to a running squad task container.

Available via: CLI, TUI

Runs without a working agent runtime — reachable even when the configured runtime cannot be started on this host.

| Argument | Kind | Required | Help |
|---|---|---|---|
| `name` | string | yes | Task name. |

| Flag | Kind | Default | Implies | Conflicts | Frontends | Help |
|---|---|---|---|---|---|---|
| `--step` | string | — | — | — | CLI, TUI | Step whose terminal to open. |
| `--read-only` | bool | false | — | — | CLI, TUI | Never send input or resize; watch only. |
| `--annotation` | string (repeatable) | [] | — | — | CLI, TUI | Integration metadata on this view, k=v (repeatable). |
| `--container` | string | — | — | — | CLI, TUI | Recorded container name or unambiguous prefix. |

### `awman squad env`

Show which env() values the squad daemon has, and where they came from.

Report every environment variable the squad daemon needs — the union of every env(NAME) overlay across the task store, the daemon's own config and AWMAN_OVERLAYS — with whether the daemon currently holds a value, where that value came from (this shell, a previous push, or the OS keychain at startup), and how long any missing one has been missing.

Values are never printed: this command reports only whether one is present. Running it with no flag also performs the ordinary coverage check, which sends a value only when it actually differs from what the daemon holds. --push re-sends every value this shell has regardless, which is what to reach for after rotating a token. --clear removes the daemon's persisted keychain item; the running daemon keeps the values it already holds.

Available via: CLI, TUI

| Flag | Kind | Default | Implies | Conflicts | Frontends | Help |
|---|---|---|---|---|---|---|
| `--push` | bool | false | — | — | CLI, TUI, API | Push every required value this shell has, whether or not it differs. |
| `--clear` | bool | false | — | — | CLI, TUI, API | Remove the daemon's persisted keychain item. |
| `--json` | bool | false | — | — | CLI, TUI, API | Emit JSON output. |

---

## `awman remote`

Connect to a remote awman API instance and execute commands.

Available via: CLI, TUI

Runs without a working agent runtime — reachable even when the configured runtime cannot be started on this host.

### `awman remote session`

Manage sessions on the remote awman API host.

Available via: CLI, TUI

Runs without a working agent runtime — reachable even when the configured runtime cannot be started on this host.

#### `awman remote session start`

Start a new session on the remote host.

Available via: CLI, TUI

Runs without a working agent runtime — reachable even when the configured runtime cannot be started on this host.

| Flag | Kind | Default | Implies | Conflicts | Frontends | Help |
|---|---|---|---|---|---|---|
| `--type` | enum: local, remote | `local` | — | — | CLI, TUI, API | Session type: 'local' or 'remote'. |
| `--workdir` | string (optional) | — | — | — | CLI, TUI, API | Working directory (required for --type local). |
| `--repo-url` | string (optional) | — | — | — | CLI, TUI, API | Repository URL (required for --type remote). |
| `--branch` | string (optional) | — | — | — | CLI, TUI, API | Branch name (optional, for --type remote). |

#### `awman remote session kill`

Kill a session on the remote host.

Available via: CLI, TUI

Runs without a working agent runtime — reachable even when the configured runtime cannot be started on this host.

| Argument | Kind | Required | Help |
|---|---|---|---|
| `session_id` | string (optional) | no | Session ID to kill. |

### `awman remote exec`

Execute a command on the remote awman API host.

Available via: CLI, TUI

Runs without a working agent runtime — reachable even when the configured runtime cannot be started on this host.

#### `awman remote exec workflow`

Alias: `wf`

Submit a workflow for execution on the remote host.

Available via: CLI, TUI

Runs without a working agent runtime — reachable even when the configured runtime cannot be started on this host.

| Argument | Kind | Required | Help |
|---|---|---|---|
| `workflow` | path | no | Path to the workflow file on the remote host (omit with --dynamic). |

| Flag | Kind | Default | Implies | Conflicts | Frontends | Help |
|---|---|---|---|---|---|---|
| `--session` | string (optional) | — | — | — | CLI, TUI, API | Session ID to use on the remote host. |
| `-f, --follow` | bool | false | — | — | CLI, TUI, API | Stream logs via SSE until the command completes. |
| `-w, --work-item` | string (optional) | — | — | — | CLI, TUI, API | Work item to use. A bare value (42, 0042, WI-42, ENG-123, PROJ-123) is looked up in the configured workItems.source. Explicit forms ignore that setting: local:<N>, a path to a local .md file, github:<N> or #<N> (issue on origin), owner/repo#<N>, a GitHub issue URL, linear:<TEAM>-<N>, linear:<issue-uuid>, https://linear.app/<workspace>/issue/<TEAM>-<N>, http:<provider>:<id>, or a URL under a configured workItems.providers baseUrl. In a named-project workflow, unscoped values +     search all project sources; use repo:<slug>:<reference> or project:<reference> to select one source. |
| `-n, --headless` | bool | false | — | — | CLI, TUI, API | Run the agent headless (print mode). |
| `--plan` | bool | false | — | `--yolo`, `--auto` | CLI, TUI, API | Start the agent in its native plan (or read-only) mode. Does not change workspace mounts. |
| `--interactive` | bool | false | — | `--headless` | CLI, TUI, API | Run the agent interactively in a terminal (PTY). Overrides a daemon worker's headless default where the worker allows it. |
| `--yolo` | bool | false | — | `--plan` | CLI, TUI, API | Enable fully autonomous mode. Implies --worktree. |
| `--auto` | bool | false | — | `--plan` | CLI, TUI, API | Enable auto permission mode. Implies --worktree. |
| `--agent` | string (optional) | — | — | — | CLI, TUI, API | Agent to use. |
| `--model` | string (optional) | — | — | — | CLI, TUI, API | Override the model used by the launched agent. |
| `-o, --overlay` | string (repeatable) | [] | — | — | CLI, TUI, API | Mount a directory or context(repo@<key>[:ro\|rw]) into the agent container. Repeatable. |
| `--agent-flag` | string (repeatable) | [] | — | — | CLI, TUI, API | Repeatable extra argument for the agent command, replacing its agents.flags entry (pass as --agent-flag=--verbose). |
| `--dynamic` | bool | false | — | — | CLI, TUI, API | Have a leader agent design and run a workflow for --work-item. Implies --yolo, --worktree, and context(workflow); the positional workflow path must be omitted. |
| `--leader` | string (optional) | — | — | — | CLI, TUI, API | Agent and model for the dynamic leader, as agent::model (e.g. claude::claude-opus-4-8). Only valid with --dynamic. |
| `--on-dirty-merge-target` | enum: ask, commit, stash, fail | — | — | — | CLI, TUI, API | What to do when the merge target has uncommitted changes before a worktree branch is merged back. |
| `--on-merge-failure` | enum: ask, agent, keep | — | — | — | CLI, TUI, API | What to do when merging a worktree branch back fails: ask, launch a fix agent, or keep the worktree. |
| `--on-existing-worktree` | enum: ask, resume, recreate, fail | — | — | — | CLI, TUI, API | What to do when the worktree for this run already exists: ask, resume it, recreate it (deletes the worktree, its branch and that branch's commits), or fail. |
| `--prerequisite-identity` | string (optional) | — | — | — | CLI, TUI, API | Git identity for commit_changes and every agent container: host (your global git identity), "Name <email>", or deny. Never granted by --yes. |
| `--prerequisite-ssh` | string (optional) | — | — | — | CLI, TUI, API | SSH key for push_branch: a key path under ~/.ssh (mounted read-only), all (the whole ~/.ssh), or deny. Never granted by --yes. |
| `--prerequisite-token` | string (optional) | — | — | — | CLI, TUI, API | GitHub token for create_pull_request, an HTTPS push_branch and poll_ci: env:NAME, acquire (the configured token command), or deny. Never granted by --yes. |
| `--prerequisite-unresolved` | enum: warn, fail | — | — | — | CLI, TUI, API | What an unsatisfied workflow prerequisite does: warn and continue, or fail before any container starts. |
| `--check-prerequisites` | bool | false | — | — | CLI, TUI, API | Run only the workflow prerequisite checks, print the report and exit 0 when all checks are satisfied or 1 when any check is missing, needs consent or is unknown. |
| `--read-only-workspace` | bool | false | — | — | CLI, TUI, API | Mount the workspace read-only; the agent can write only to /awman/output, mounted contexts and /tmp. |

#### `awman remote exec prompt`

Send a one-shot prompt to the remote host.

Available via: CLI, TUI

Runs without a working agent runtime — reachable even when the configured runtime cannot be started on this host.

| Argument | Kind | Required | Help |
|---|---|---|---|
| `prompt` | trailing args | no | The prompt text to send to the agent. |

| Flag | Kind | Default | Implies | Conflicts | Frontends | Help |
|---|---|---|---|---|---|---|
| `--session` | string (optional) | — | — | — | CLI, TUI, API | Session ID to use on the remote host. |
| `-f, --follow` | bool | false | — | — | CLI, TUI, API | Stream logs via SSE until the command completes. |
| `-n, --headless` | bool | false | — | — | CLI, TUI, API | Run the agent headless (print mode). |
| `--plan` | bool | false | — | `--yolo`, `--auto` | CLI, TUI, API | Start the agent in its native plan (or read-only) mode. Does not change workspace mounts. |
| `--yolo` | bool | false | — | `--plan` | CLI, TUI, API | Enable fully autonomous mode. |
| `--auto` | bool | false | — | `--plan` | CLI, TUI, API | Enable auto permission mode. |
| `--agent` | string (optional) | — | — | — | CLI, TUI, API | Agent to use (overrides .awman/config.json). |
| `--model` | string (optional) | — | — | — | CLI, TUI, API | Override the model used by the launched agent. |
| `-o, --overlay` | string (repeatable) | [] | — | — | CLI, TUI, API | Mount a directory or context(repo@<key>[:ro\|rw]) into the agent container. Repeatable. |
| `--agent-flag` | string (repeatable) | [] | — | — | CLI, TUI, API | Repeatable extra argument for the agent command, replacing its agents.flags entry (pass as --agent-flag=--verbose). |
| `-w, --work-item` | string (optional) | — | — | — | CLI, TUI, API | Work item to use. A bare value (42, 0042, WI-42, ENG-123, PROJ-123) is looked up in the configured workItems.source. Explicit forms ignore that setting: local:<N>, a path to a local .md file, github:<N> or #<N> (issue on origin), owner/repo#<N>, a GitHub issue URL, linear:<TEAM>-<N>, linear:<issue-uuid>, https://linear.app/<workspace>/issue/<TEAM>-<N>, http:<provider>:<id>, or a URL under a configured workItems.providers baseUrl. In a named-project workflow, unscoped values +     search all project sources; use repo:<slug>:<reference> or project:<reference> to select one source. |
| `--interactive` | bool | false | — | `--headless` | CLI, TUI, API | Run the agent interactively in a terminal (PTY). Overrides a daemon worker's headless default where the worker allows it. |
| `--read-only-workspace` | bool | false | — | — | CLI, TUI, API | Mount the workspace read-only; the agent can write only to /awman/output, mounted contexts and /tmp. |
| `--prerequisite-identity` | string (optional) | — | — | — | CLI, TUI, API | Git identity for commit_changes and every agent container: host (your global git identity), "Name <email>", or deny. Never granted by --yes. |

---

## `awman new`

Create a new awman artefact (spec, workflow, skill, or agent definition).

Available via: CLI, TUI

### `awman new spec`

Create a new work item spec.

Available via: CLI, TUI

| Flag | Kind | Default | Implies | Conflicts | Frontends | Help |
|---|---|---|---|---|---|---|
| `--json` | bool | false | `--headless` | — | CLI, TUI, API | Print the outcome as JSON and run headless. |
| `--title` | string (optional) | — | — | — | CLI, TUI, API | Supply the title/name instead of asking for it. |
| `--prompt` | string (optional) | — | — | — | CLI, TUI, API | Supply the summary for the authoring agent instead of asking for it. |
| `--yolo` | bool | false | — | — | CLI, TUI, API | Launch the authoring agent in its most permissive mode. |
| `--kind` | enum: feature, bug, task, enhancement | — | — | — | CLI, TUI, API | Work item type. |
| `-n, --headless` | bool | false | — | — | CLI, TUI, API | Run the authoring agent headless (print mode). |
| `-w, --work-item` | string (optional) | — | — | — | CLI, TUI, API | Work item to use. A bare value (42, 0042, WI-42, ENG-123, PROJ-123) is looked up in the configured workItems.source. Explicit forms ignore that setting: local:<N>, a path to a local .md file, github:<N> or #<N> (issue on origin), owner/repo#<N>, a GitHub issue URL, linear:<TEAM>-<N>, linear:<issue-uuid>, https://linear.app/<workspace>/issue/<TEAM>-<N>, http:<provider>:<id>, or a URL under a configured workItems.providers baseUrl. In a named-project workflow, unscoped values +     search all project sources; use repo:<slug>:<reference> or project:<reference> to select one source. |

### `awman new workflow`

Create a new workflow with an agent.

Available via: CLI, TUI

| Flag | Kind | Default | Implies | Conflicts | Frontends | Help |
|---|---|---|---|---|---|---|
| `--json` | bool | false | `--headless` | — | CLI, TUI, API | Print the outcome as JSON and run headless. |
| `--title` | string (optional) | — | — | — | CLI, TUI, API | Supply the title/name instead of asking for it. |
| `--prompt` | string (optional) | — | — | — | CLI, TUI, API | Supply the summary for the authoring agent instead of asking for it. |
| `--yolo` | bool | false | — | — | CLI, TUI, API | Launch the authoring agent in its most permissive mode. |
| `-n, --headless` | bool | false | — | — | CLI, TUI, API | Run the authoring agent headless (print mode). |
| `--global` | bool | false | — | — | CLI, TUI, API | Write to ~/.awman/workflows/<name> instead of the current repo. |
| `--format` | enum: toml, yaml | `toml` | — | — | CLI, TUI, API | Output file format. |

### `awman new skill`

Create a new skill with an agent, or pull a published library.

Available via: CLI, TUI

| Flag | Kind | Default | Implies | Conflicts | Frontends | Help |
|---|---|---|---|---|---|---|
| `--json` | bool | false | `--headless` | — | CLI, TUI, API | Print the outcome as JSON and run headless. |
| `--title` | string (optional) | — | — | — | CLI, TUI, API | Supply the title/name instead of asking for it. |
| `--prompt` | string (optional) | — | — | — | CLI, TUI, API | Supply the summary for the authoring agent instead of asking for it. |
| `--yolo` | bool | false | — | — | CLI, TUI, API | Launch the authoring agent in its most permissive mode. |
| `-n, --headless` | bool | false | — | — | CLI, TUI, API | Run the authoring agent headless (print mode). |
| `--global` | bool | false | — | — | CLI, TUI, API | Write to ~/.awman/skills/<name>/ instead of the current repo. |
| `--project` | bool | false | — | `--global`, `--pull`, `--pull-all`, `--subdir` | CLI, TUI, API | Author in the current named project's project-owned settings. |
| `--pull` | string (optional) | — | — | `--pull-all`, `--global` | CLI, TUI, API | Pull (or refresh) a published skills library from GitHub, e.g. github.com/obra/superpowers. |
| `--pull-all` | bool | false | — | `--pull`, `--subdir`, `--global` | CLI, TUI, API | Refresh every previously-pulled skills library. |
| `--subdir` | string (optional) | — | — | `--pull-all` | CLI, TUI, API | Subdirectory inside the pulled repo containing skills (default: skills). |

### `awman new agent`

Create a custom agent definition in .awman/agents/<name>.toml.

Available via: CLI, TUI

| Argument | Kind | Required | Help |
|---|---|---|---|
| `name` | string | yes | Agent name; becomes the file stem (lowercase letters, digits, '-' and '_'). |

| Flag | Kind | Default | Implies | Conflicts | Frontends | Help |
|---|---|---|---|---|---|---|
| `--json` | bool | false | `--headless` | — | CLI, TUI, API | Print the outcome as JSON and run headless. |
| `--prompt` | string (optional) | — | — | — | CLI, TUI, API | Supply the summary for the authoring agent instead of asking for it. |
| `--yolo` | bool | false | — | — | CLI, TUI, API | Launch the authoring agent in its most permissive mode. |
| `-n, --headless` | bool | false | — | — | CLI, TUI, API | Run the authoring agent headless. |
| `--global` | bool | false | — | — | CLI, TUI, API | Write to ~/.awman/agents/<name>.toml instead of the current repo. |
| `--from` | enum: crush, maki, pi | — | — | — | CLI, TUI, API | Seed the agent session with a shipped example definition. |

---

## `awman edit`

Edit an existing spec, workflow, skill, or agent definition.

Available via: CLI, TUI

### `awman edit spec`

Edit an existing work item spec.

Available via: CLI, TUI

| Argument | Kind | Required | Help |
|---|---|---|---|
| `ref` | string | yes | Work item reference: configured-source value (including ENG-123 with workItems.source=linear), local:<N> or Markdown path, github:<N>, #<N>, owner/repo#N, GitHub URL, linear:<TEAM>-<N>, linear:<issue-uuid>, https://linear.app/<workspace>/issue/<TEAM>-<N>, or configured HTTP provider reference. |

| Flag | Kind | Default | Implies | Conflicts | Frontends | Help |
|---|---|---|---|---|---|---|
| `--amend` | bool | false | — | — | CLI, TUI, API | Review and amend the existing item using available evidence. |
| `-n, --headless` | bool | false | — | — | CLI, TUI, API | Run the edit agent without interactive input. |
| `--prompt` | string (optional) | — | — | — | CLI, TUI, API | Describe the changes to make. |
| `--json` | bool | false | `--headless` | — | CLI, TUI, API | Print the edit outcome as JSON and run headless. |
| `--yolo` | bool | false | — | — | CLI, TUI, API | Automatically approve agent actions. |
| `--auto` | bool | false | — | — | CLI, TUI, API | Run the agent in automatic mode. |
| `--agent` | string (optional) | — | — | — | CLI, TUI, API | Select the agent to run. |
| `--model` | string (optional) | — | — | — | CLI, TUI, API | Override the selected agent's model. |
| `--overlay` | string (repeatable) | [] | — | — | CLI, TUI, API | Add an overlay to the agent session. |
| `--agent-flag` | string (repeatable) | [] | — | — | CLI, TUI, API | Pass a flag to the agent (replaces configured agent flags). |

### `awman edit workflow`

Edit an existing workflow.

Available via: CLI, TUI

| Argument | Kind | Required | Help |
|---|---|---|---|
| `ref` | string | yes | Existing artifact name or path. |

| Flag | Kind | Default | Implies | Conflicts | Frontends | Help |
|---|---|---|---|---|---|---|
| `--amend` | bool | false | — | — | CLI, TUI, API | Review and amend the existing item using available evidence. |
| `-n, --headless` | bool | false | — | — | CLI, TUI, API | Run the edit agent without interactive input. |
| `--prompt` | string (optional) | — | — | — | CLI, TUI, API | Describe the changes to make. |
| `--json` | bool | false | `--headless` | — | CLI, TUI, API | Print the edit outcome as JSON and run headless. |
| `--yolo` | bool | false | — | — | CLI, TUI, API | Automatically approve agent actions. |
| `--auto` | bool | false | — | — | CLI, TUI, API | Run the agent in automatic mode. |
| `--agent` | string (optional) | — | — | — | CLI, TUI, API | Select the agent to run. |
| `--model` | string (optional) | — | — | — | CLI, TUI, API | Override the selected agent's model. |
| `--overlay` | string (repeatable) | [] | — | — | CLI, TUI, API | Add an overlay to the agent session. |
| `--agent-flag` | string (repeatable) | [] | — | — | CLI, TUI, API | Pass a flag to the agent (replaces configured agent flags). |
| `--global` | bool | false | — | — | CLI, TUI, API | Select the global artifact. |

### `awman edit skill`

Edit an existing skill.

Available via: CLI, TUI

| Argument | Kind | Required | Help |
|---|---|---|---|
| `ref` | string | yes | Existing artifact name or path. |

| Flag | Kind | Default | Implies | Conflicts | Frontends | Help |
|---|---|---|---|---|---|---|
| `--amend` | bool | false | — | — | CLI, TUI, API | Review and amend the existing item using available evidence. |
| `-n, --headless` | bool | false | — | — | CLI, TUI, API | Run the edit agent without interactive input. |
| `--prompt` | string (optional) | — | — | — | CLI, TUI, API | Describe the changes to make. |
| `--json` | bool | false | `--headless` | — | CLI, TUI, API | Print the edit outcome as JSON and run headless. |
| `--yolo` | bool | false | — | — | CLI, TUI, API | Automatically approve agent actions. |
| `--auto` | bool | false | — | — | CLI, TUI, API | Run the agent in automatic mode. |
| `--agent` | string (optional) | — | — | — | CLI, TUI, API | Select the agent to run. |
| `--model` | string (optional) | — | — | — | CLI, TUI, API | Override the selected agent's model. |
| `--overlay` | string (repeatable) | [] | — | — | CLI, TUI, API | Add an overlay to the agent session. |
| `--agent-flag` | string (repeatable) | [] | — | — | CLI, TUI, API | Pass a flag to the agent (replaces configured agent flags). |
| `--global` | bool | false | — | — | CLI, TUI, API | Select the global artifact. |

### `awman edit agent`

Edit an existing custom agent definition.

Available via: CLI, TUI

| Argument | Kind | Required | Help |
|---|---|---|---|
| `ref` | string | yes | Existing artifact name or path. |

| Flag | Kind | Default | Implies | Conflicts | Frontends | Help |
|---|---|---|---|---|---|---|
| `--amend` | bool | false | — | — | CLI, TUI, API | Review and amend the existing item using available evidence. |
| `-n, --headless` | bool | false | — | — | CLI, TUI, API | Run the edit agent without interactive input. |
| `--prompt` | string (optional) | — | — | — | CLI, TUI, API | Describe the changes to make. |
| `--json` | bool | false | `--headless` | — | CLI, TUI, API | Print the edit outcome as JSON and run headless. |
| `--yolo` | bool | false | — | — | CLI, TUI, API | Automatically approve agent actions. |
| `--auto` | bool | false | — | — | CLI, TUI, API | Run the agent in automatic mode. |
| `--agent` | string (optional) | — | — | — | CLI, TUI, API | Select the agent to run. |
| `--model` | string (optional) | — | — | — | CLI, TUI, API | Override the selected agent's model. |
| `--overlay` | string (repeatable) | [] | — | — | CLI, TUI, API | Add an overlay to the agent session. |
| `--agent-flag` | string (repeatable) | [] | — | — | CLI, TUI, API | Pass a flag to the agent (replaces configured agent flags). |
| `--global` | bool | false | — | — | CLI, TUI, API | Select the global artifact. |

---

## `awman clean`

Remove what earlier awman runs left behind in every installed runtime and in awman's own data.

Lists stopped awman containers, unreferenced awman images, orphaned worktrees, finished workflow data, closed API sessions and unused builtin runtime storage, whichever runtime is selected. Each entry shows its store, its size and, when it is kept, the reason. Only entries awman owns and nothing uses are deleted, after a confirmation. Exits 0 on success, 1 when a deletion failed and 2 when confirmation is needed but cannot be asked.

Available via: CLI, TUI

Runs without a working agent runtime — reachable even when the configured runtime cannot be started on this host.

| Flag | Kind | Default | Implies | Conflicts | Frontends | Help |
|---|---|---|---|---|---|---|
| `-y, --yes` | bool | false | — | — | CLI, TUI | Skip the confirmation prompt (for scripting). |
| `--dry-run` | bool | false | — | — | CLI, TUI | List what would be removed without deleting anything. |
| `--squad-env` | bool | false | — | — | CLI, TUI | Also remove the squad environment saved in the OS keychain. A running squad keeps its copy in memory; a restart loses it. |

---

## `awman link`

Link this machine to a work server.

Use awman link https://server.example.

Available via: CLI, TUI

Runs without a working agent runtime — reachable even when the configured runtime cannot be started on this host.

| Argument | Kind | Required | Help |
|---|---|---|---|
| `target` | string | yes | A work server URL. |

| Flag | Kind | Default | Implies | Conflicts | Frontends | Help |
|---|---|---|---|---|---|---|
| `--name` | string | — | — | — | CLI | Server entry name. |
| `--label` | string (repeatable) | [] | — | — | CLI | Worker label k=v (repeatable). |
| `--token` | string | — | — | — | CLI | Static server token; - reads stdin. |

---

## `awman queue`

List eligible work items or pick one to run.

Available via: CLI, TUI

Runs without a working agent runtime — reachable even when the configured runtime cannot be started on this host.

| Flag | Kind | Default | Implies | Conflicts | Frontends | Help |
|---|---|---|---|---|---|---|
| `--server` | string | — | — | — | CLI | Limit the queue to this linked work server. |
| `--json` | bool | false | — | — | CLI | Print queue items as JSON and disable prompts. |

### `awman queue pick`

Claim and run an eligible work item.

Available via: CLI, TUI

Runs without a working agent runtime — reachable even when the configured runtime cannot be started on this host.

| Argument | Kind | Required | Help |
|---|---|---|---|
| `item-id` | string | no | Work item ID to claim. |

| Flag | Kind | Default | Implies | Conflicts | Frontends | Help |
|---|---|---|---|---|---|---|
| `--server` | string | — | — | — | CLI | Limit the picker to this linked work server. |
| `--json` | bool | false | — | — | CLI | Print the completed command result as JSON and disable prompts. |

---

## `awman project`

Manage named projects.

Available via: CLI, TUI

### `awman project setup`

Prepare the current project's own setup and images. Run it in a session of a project that uses project-owned setup.

Available via: CLI, TUI, API

| Flag | Kind | Default | Implies | Conflicts | Frontends | Help |
|---|---|---|---|---|---|---|
| `--headless` | bool | false | — | — | CLI, TUI, API | Use unattended setup answers and run an explicitly requested audit in print mode. |
| `--audit` | bool | false | — | `--no-audit` | CLI, TUI, API | Run the Dockerfile refresh agent over every bound repository, then rebuild the project images. |
| `--no-audit` | bool | false | — | `--audit` | CLI, TUI, API | Do not run the Dockerfile refresh agent, and do not ask. |
| `--build` | bool | false | — | — | CLI, TUI, API | Build the project base and agent images from the project folder. |
| `--agent` | string | — | — | — | CLI, TUI, API | Agent to prepare and to run the refresh with; defaults to the configured agent. |

### `awman project create`

Create a named project.

Create a named project that binds one or more local repositories or working directories. Each binding is checked and authorized now; nothing is created if any check fails.

Available via: CLI, TUI

Runs without a working agent runtime — reachable even when the configured runtime cannot be started on this host.

| Argument | Kind | Required | Help |
|---|---|---|---|
| `name` | string | yes | Display name of the project. |

| Flag | Kind | Default | Implies | Conflicts | Frontends | Help |
|---|---|---|---|---|---|---|
| `--repo` | string (repeatable) | [] | — | — | CLI, TUI | Bind a Git repository: [SLUG=]PATH. Repeatable; the first is the default primary. |
| `--directory` | string (repeatable) | [] | — | — | CLI, TUI | Bind a plain directory (directory mount scope): [SLUG=]PATH. Repeatable. |
| `--primary` | string | — | — | — | CLI, TUI | The default primary repository, by slug or path. |
| `--setup-source` | enum: primary-repo, project | — | — | — | CLI, TUI | Where ordinary setup comes from: primary-repo (the primary repository's .awman) or project (the project's own folder). |
| `--default-agent` | string | — | — | — | CLI, TUI | Default agent for a project with project-owned setup. |
| `--json` | bool | false | — | — | CLI, TUI | Print the result as JSON. |

### `awman project list`

List named projects.

Available via: CLI, TUI

Runs without a working agent runtime — reachable even when the configured runtime cannot be started on this host.

| Flag | Kind | Default | Implies | Conflicts | Frontends | Help |
|---|---|---|---|---|---|---|
| `--json` | bool | false | — | — | CLI, TUI | Print the result as JSON. |

### `awman project show`

Show a project's repositories, setup source and status.

Show a project's repositories with their mount scopes, the default primary, the setup source, the status and the revision. For a project that changed outside awman it also shows the binding review (`project approve` uses the same review).

Available via: CLI, TUI

Runs without a working agent runtime — reachable even when the configured runtime cannot be started on this host.

| Argument | Kind | Required | Help |
|---|---|---|---|
| `project` | string | yes | Project name or ID. |

| Flag | Kind | Default | Implies | Conflicts | Frontends | Help |
|---|---|---|---|---|---|---|
| `--json` | bool | false | — | — | CLI, TUI | Print the result as JSON. |

### `awman project edit`

Change a project's name, repositories, primary, setup source or settings.

Change a project in one save: every requested change is validated together, every resulting binding is re-authorized, and the project file is written once or not at all. Project settings use --config-set/--config-unset; `project.*` metadata is not a setting. A project that changed outside awman must be approved first.

Available via: CLI, TUI

Runs without a working agent runtime — reachable even when the configured runtime cannot be started on this host.

| Argument | Kind | Required | Help |
|---|---|---|---|
| `project` | string | yes | Project name or ID. |

| Flag | Kind | Default | Implies | Conflicts | Frontends | Help |
|---|---|---|---|---|---|---|
| `--name` | string | — | — | — | CLI, TUI | Rename the project (its ID does not change). |
| `--add-repo` | string (repeatable) | [] | — | — | CLI, TUI | Add a Git repository: [SLUG=]PATH. Repeatable. |
| `--add-directory` | string (repeatable) | [] | — | — | CLI, TUI | Add a plain directory (directory mount scope): [SLUG=]PATH. Repeatable. |
| `--remove-repo` | string (repeatable) | [] | — | — | CLI, TUI | Remove a repository by slug or ID. Its files are not touched. Repeatable. |
| `--mount-scope` | string (repeatable) | [] | — | — | CLI, TUI | Change a repository's mount scope: REPO=git-root\|directory. Repeatable. |
| `--primary` | string | — | — | — | CLI, TUI | The default primary repository, by slug or ID. |
| `--setup-source` | enum: primary-repo, project | — | — | — | CLI, TUI | Where ordinary setup comes from: primary-repo (the primary repository's .awman) or project (the project's own folder). |
| `--config-set` | string (repeatable) | [] | — | — | CLI, TUI | Set a project setting: KEY=VALUE (as `config set` parses it). Repeatable. |
| `--config-unset` | string (repeatable) | [] | — | — | CLI, TUI | Remove a project setting: KEY. Repeatable. |
| `--dry-run` | bool | false | — | — | CLI, TUI | Show the changes, affected repositories and any problems without saving. |
| `--revision` | string | — | — | — | CLI, TUI | The project revision this change starts from (from `project show --json`). A stale revision changes nothing. Defaults to the revision this command reads and shows. |
| `--json` | bool | false | — | — | CLI, TUI | Print the result as JSON. |

### `awman project approve`

Review and approve a project's changed repositories or setup source.

Show what changed since the project was last approved — added, removed and moved repositories, mount scopes, the primary and the setup source — and every current repository. With --yes, re-check and authorize every repository and approve exactly the reviewed revision.

Available via: CLI, TUI

Runs without a working agent runtime — reachable even when the configured runtime cannot be started on this host.

| Argument | Kind | Required | Help |
|---|---|---|---|
| `project` | string | yes | Project name or ID. |

| Flag | Kind | Default | Implies | Conflicts | Frontends | Help |
|---|---|---|---|---|---|---|
| `--yes` | bool | false | — | — | CLI, TUI | Commit the change. Without it the command only shows what it would do. |
| `--revision` | string | — | — | — | CLI, TUI | The project revision this change starts from (from `project show --json`). A stale revision changes nothing. Defaults to the revision this command reads and shows. |
| `--json` | bool | false | — | — | CLI, TUI | Print the result as JSON. |

### `awman project delete`

Delete a project's own folder. Its repositories are not touched.

Show the project folder that would be removed and the repositories that stay. With --yes, remove the folder. Refused while a session, job or run of the project is active.

Available via: CLI, TUI

Runs without a working agent runtime — reachable even when the configured runtime cannot be started on this host.

| Argument | Kind | Required | Help |
|---|---|---|---|
| `project` | string | yes | Project name or ID. |

| Flag | Kind | Default | Implies | Conflicts | Frontends | Help |
|---|---|---|---|---|---|---|
| `--yes` | bool | false | — | — | CLI, TUI | Commit the change. Without it the command only shows what it would do. |
| `--revision` | string | — | — | — | CLI, TUI | The project revision this change starts from (from `project show --json`). A stale revision changes nothing. Defaults to the revision this command reads and shows. |
| `--json` | bool | false | — | — | CLI, TUI | Print the result as JSON. |

---

[← Cleaning Up](13-cleaning-up.md) · [Back to contents](contents.md)
