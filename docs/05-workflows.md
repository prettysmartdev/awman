# Workflows

A workflow breaks a large implementation task into discrete phases — for example: plan → implement → review → docs. Each phase runs as its own agent session. You review the output between phases and decide whether to advance, retry, or redirect.

Workflows are files you write and commit to your repo — in TOML or YAML format. awman parses them into an execution plan and runs them inside Docker containers, pausing between steps for your input. Optional `setup` and `teardown` sections allow you to prepare the environment before the first step (e.g., installing dependencies, checking out branches) and perform post-workflow actions (e.g., running tests, creating pull requests).

Markdown workflow files (`.md`) are not supported. Convert any you have to TOML or YAML using the examples below; every step definition maps directly.

---

## When to use workflows

Workflows are useful when:

- The task is complex enough that you want the agent to plan before coding
- You want multiple review checkpoints (e.g. review the plan before implementation starts)
- You want documentation generated as a separate step after implementation
- You're running in `--yolo` mode and want structured auto-advancement instead of a single long session

---

## Quick start

```sh
# Run a workflow file
awman exec workflow aspec/workflows/implement-hard.toml

# Run a workflow and associate a work item for template variable substitution
awman exec workflow aspec/workflows/implement-hard.toml --work-item 0027

# Run a workflow against a GitHub issue, regardless of workItems.source
awman exec workflow aspec/workflows/implement-hard.toml --work-item github:84

# Run a workflow against a Linear issue
awman exec workflow aspec/workflows/implement-hard.toml --work-item linear:ENG-123

# Run a workflow without a work item
awman exec workflow aspec/workflows/dependency-upgrade.toml

# Let awman design and run the workflow automatically for a work item
awman exec workflow --dynamic --work-item 42
```

Use `exec workflow` to run any workflow file. If you don't want to write a workflow file yourself, see [Dynamic Workflows](06-dynamic-workflows.md) — `--dynamic` launches a leader agent that designs a purpose-built workflow for its required work item and then executes it automatically. A regular workflow can run without a work item; associate one with `--work-item` for template substitution. A missing or unreadable reference is an error, and dynamic workflows require an item. See [API mode](09-api-and-remote-mode.md) for usage in CI and scripting contexts. For GitHub and Linear work items, see [GitHub and Linear integration](10-github-integration.md).

The TUI shows the **Workflow Overview** between the execution window and the command box. After each step, press **Enter** to advance or **Esc** to pause. State is saved so you can resume later.

---

## Creating a workflow file

Use `awman new workflow` to create a workflow file interactively without having to remember the schema by hand.

### Creating with an agent

```sh
awman new workflow
awman new workflow --format yaml
awman new workflow --headless --title "Release checks" --prompt "Lint and test before packaging" --yolo
```

Awman asks only for a title and summary. The title becomes the filename slug.
It then launches an agent to author the workflow, including its steps,
dependencies and prompts. Discuss refinements directly with the agent.
TOML is the default; `--format yaml` selects YAML. Repository files are created
under `aspec/workflows/` and existing files are never overwritten by creation.

Use `--title` and `--prompt` to supply the initial answers. Both are required
for headless creation. `--json` implies headless mode and prints the outcome as
JSON. `--yolo` selects the agent's configured most-permissive mode.

### Editing a workflow

```sh
awman edit workflow release             # the agent asks what you want to change, then edits
awman edit workflow release --amend                 # reconcile the workflow with the commands and files it references
awman edit workflow release --global --prompt "Add a lint step before tests"
```

`awman edit workflow <name-or-path>` changes an existing workflow; it never creates one. Repo workflows are edited in place and keep their format (a `.yaml` workflow stays YAML); global workflows are edited on a staged copy that awman validates and publishes back to `~/.awman/workflows/`. A workflow that no longer parses after the edit is left as written, with the problems listed, so you can run the edit again to repair it. See [Editing existing artifacts](03-agent-sessions.md#editing-existing-artifacts) for target selection, saving, and recovery.

### Global workflows

```sh
awman new workflow --global
```

Writes to `~/.awman/workflows/<name>.<ext>` instead of the current repo. Use this to build a personal library of reusable workflows that travel with you across projects.

Global authoring uses a private staged copy of the target file in the repository context. The agent sees that copy and the current repository; your home directory is not mounted. After the session, awman validates and saves the file. Run this inside a Git repository.

### Flags and failure handling

| Flag | Description |
|------|-------------|
| `--title`, `--prompt` | Supply the title and summary instead of asking |
| `--headless`, `-n` | Run without interactive input |
| `--json` | Print the result as JSON; implies headless mode |
| `--yolo` | Use the agent's configured most-permissive mode |
| `--global` | Save under `~/.awman/workflows/` |
| `--format` | `toml` (default) or `yaml` |

An existing target is refused; use `edit workflow` to change it. An agent failure
or invalid result fails the command. Local files remain available for repair;
a failed save of a global workflow retains a draft and reports its path.
Cancellation does not roll back edits already made.

## Workflow file formats

awman supports two workflow file formats: **TOML** (`.toml`) and **YAML** (`.yml` / `.yaml`). The format is detected automatically from the file extension. Both formats produce identical execution behaviour — you can pass either to `exec workflow` interchangeably.

| Extension | Format |
|-----------|--------|
| `.toml` | TOML |
| `.yml` or `.yaml` | YAML |

Any other extension is rejected with:

```
unsupported workflow format: expected .toml, .yml, or .yaml
```

### Top-level fields

| Field | Type | Description |
|-------|------|-------------|
| `title` | string | Optional label shown at the top of the run. `name` is accepted as an alias |
| `agent` | string | Default agent for steps that don't set `agent`. Takes precedence over `--agent` and config |
| `model` | string | Default model for steps that don't set `model`. Takes precedence over `--model` |
| `overlays` | array of strings | Overlays applied to every agent step — see [Overlays](08-overlays.md) |
| `teardown_on_failure` | bool | Run teardown even when the workflow fails. Defaults to `false` — see [Teardown on failure](#teardown-on-failure) |
| `step` (TOML) / `steps` (YAML) | array | The agent steps. TOML also accepts `[[steps]]` |
| `setup` / `teardown` | array | Optional shell phases — see [Setup and teardown phases](#setup-and-teardown-phases) |

### Step fields

All steps support the same fields:

| Field | Type | Required | Description |
|-------|------|----------|-------------|
| `name` | string | yes | Unique step identifier within the workflow |
| `prompt` | string | yes | Prompt template sent to the agent |
| `depends_on` | array of strings | no | Names of steps that must complete before this one runs |
| `agent` | string | no | Run this step with a specific agent instead of the default. Valid values: `claude`, `codex`, `opencode`, `opencode-v2`, `cursor`, `antigravity`, `copilot`, `cline`, [`aw`](03-agent-sessions.md#aw-agent-wasm), or a [custom agent](15-custom-agents.md) name |
| `model` | string | no | Run this step with a specific model. Overrides any `--model` flag |
| `overlays` | array of strings | no | Overlays applied to this step only — see [Workflow step overlays](08-overlays.md#workflow-step-overlays) |
| `abort_on_failure` | bool | no | When `true`, a failure here stops the whole workflow (and kills any running parallel peers) instead of prompting. Defaults to `false` |
| `read_only_workspace` | bool | no | Mount the workspace read-only for this agent step. Independent of `--plan`; see [`--read-only-workspace`](03-agent-sessions.md#--read-only-workspace) |
| `settings_profile` | string | no | Use this [settings profile](03-agent-sessions.md#settings-profiles) for the step instead of the command's `--settings-profile`. The same validated name rules apply |
| `repo` | string | no | In a [named project](#workflows-in-a-project) only: the slug of the repository the step starts in. Defaults to the primary repository |
| `repos` | array of strings | no | In a [named project](#workflows-in-a-project) only: repository slugs mounted for this step. Omit to mount all bound repositories. |

Field names are **lowercase only** (`name`, `depends_on`, `agent`, `model`, `prompt`, `overlays`, `abort_on_failure`, `read_only_workspace`, `settings_profile`, `repo`, `repos`). Uppercase variants are not accepted. Unknown fields (e.g. `dependson`, `Prompt`) are rejected as errors so that typos do not silently take effect.

### TOML (`.toml`)

Steps are declared as an array of tables using `[[step]]`. The optional `title` string appears at the top level.

```toml
title = "Implement Feature Workflow"   # optional

[[step]]
name = "plan"
prompt = """
Read the following work item and produce an implementation plan.

{{work_item_content}}
"""

[[step]]
name = "implement"
depends_on = ["plan"]
prompt = """
Implement work item {{work_item_number}} according to the plan.

Follow the spec: {{work_item_section:[Implementation Details]}}
"""

[[step]]
name = "review"
depends_on = ["implement"]
prompt = """
Review the changes from the implement step for correctness and style.
"""

[[step]]
name = "docs"
depends_on = ["implement"]
prompt = """
Write documentation for work item {{work_item_number}}.
"""
```

Use TOML triple-quoted strings (`"""…"""`) for multiline prompts. Newlines and `{{template_vars}}` are preserved exactly.

### YAML (`.yml` / `.yaml`)

Steps are declared as a sequence under the `steps` key. The optional `title` string appears at the top level.

```yaml
title: "Implement Feature Workflow"   # optional

steps:
  - name: plan
    prompt: |
      Read the following work item and produce an implementation plan.

      {{work_item_content}}

  - name: implement
    depends_on: [plan]
    prompt: |
      Implement work item {{work_item_number}} according to the plan.

      Follow the spec: {{work_item_section:[Implementation Details]}}

  - name: review
    depends_on: [implement]
    prompt: |
      Review the changes from the implement step for correctness and style.

  - name: docs
    depends_on: [implement]
    prompt: |
      Write documentation for work item {{work_item_number}}.
```

Use YAML literal blocks (`|`) for multiline prompts. `depends_on` must be a YAML sequence — not a bare string. Newlines and `{{template_vars}}` are preserved exactly.

---

## Setup and teardown phases

Workflows can include optional `setup` and `teardown` sections to prepare the environment before the main steps and perform post-workflow actions.

**Setup phase** runs before the first main step and is intended for:
- Checking out or creating a Git branch
- Pulling latest changes
- Installing dependencies
- Running build or configuration scripts
- Cloning additional repositories needed by the workflow

**Teardown phase** runs after all main steps complete (or on failure, if `teardown_on_failure` is enabled) and is intended for:
- Running tests
- Committing changes
- Creating pull requests
- Pushing branches to a remote
- Cleanup operations

All setup and teardown steps execute inside the project's **base container image** — the same isolated Docker container used for agent steps. Workflow commands run in fresh containers; host prerequisite operations include Git metadata probes, an explicitly requested local identity write, fixed `gh auth` commands, and token acquisition. Repository acquisition commands require exact-executable approval; globally configured acquisition commands use the operator's existing authorization and are listed in every report. Each step container is built with only that step's overlays and is removed as soon as the step finishes. In the TUI and an interactive CLI session, steps use an attached terminal, including Git operations that use a granted SSH key. Runs holding token grants use filtered, streamed output instead — see [Container execution model](#container-execution-model).


### Workflow prerequisite checks

Before starting a workflow, awman checks its agent images, credentials, Git requirements and container tools together. Static workflows check their specific steps; dynamic workflows check all possible workflow requirements and all agents available to the leader. This single pass finishes before the leader or any workflow step starts. In an interactive run, awman shows a report and asks before using host credentials. In headless runs, it uses only credentials already available through the selected policy or explicit flags; `--yes` does not grant credentials. If requirements remain unresolved, a headless static workflow fails before launch by default; interactive, dynamic and squad runs warn by default. Set `--prerequisite-unresolved warn` to continue with a warning, or `fail` to stop when a requirement remains missing or needs consent.

The requirements depend on the steps and the repository's remote:

| Workflow need | When it is needed | What awman checks or supplies |
|---|---|---|
| Agent images | Every selected agent, including the dynamic leader | Images are included in the same prerequisite report and prepared before any agent starts. |
| Git identity | `commit_changes` and any run with a fixed identity grant | Without a fixed grant, a complete `user.name` and `user.email` in the repository/worktree config is used directly for `commit_changes`. A fixed identity granted by the prerequisite policy (for example, with `--prerequisite-identity`) takes precedence and is also set in every workflow container, including the dynamic leader and setup/teardown steps, and is used for the leftover commit. If identity is missing, you can provide one for this run or explicitly allow use of your host Git identity. awman does not change your global Git configuration. |
| SSH access | `push_branch` when the remote uses SSH | awman checks for a usable key and the `ssh` tool in the base image. With consent, it mounts a selected key read-only, or the whole `~/.ssh` directory if you choose that broader access. |
| GitHub token | GitHub HTTPS `clone_repo` / `pull_branch`, `create_pull_request`, HTTPS `push_branch`, and token-authenticated `poll_ci` | awman can use a token from an approved host variable, `gh auth token`, a token you paste, or a configured `acquire` command. Credentials are supplied only to the steps that need them. For `poll_ci`, an already-authenticated host `gh` may be used without a token grant. |
| GitHub CLI | `create_pull_request` and some GitHub operations | The base image must contain `gh` for `create_pull_request`; awman checks the image before execution. |
| Push before pull request | `create_pull_request` | A preceding teardown `push_branch` step or an existing upstream branch is required. |

#### The prerequisite report

In an interactive run (the TUI, or the CLI on a terminal), awman first reports which checks are running and their results, then shows the report. Each check has one entry: a mark (`✗` missing, `!` needs your consent, `?` could not be checked, `✓` satisfied), its name and status, and the detail underneath. The checks that need your attention are listed first. In the TUI, satisfied checks start collapsed into an **N/M satisfied** block; press **s** to expand or collapse them. Long reports scroll with **↑ / ↓ / PgUp / PgDn**, and the choices stay on screen. Prerequisite questions use numbered choices in display order, continuing with letters for longer lists.

Under the checks, the report says what happens if you continue:

- **Enter to configure missing prerequisites**: awman asks about each item that needs attention, one at a time, and offers the fixes it can apply (mount a key, use or paste a token, enter an identity). Continuing also approves preparation of the listed missing or stale images; credential use still requires an explicit choice or an existing grant.
- **Esc** (or **Ctrl-C**): cancel before anything starts.

If you leave items unresolved after the questions, by declining or picking "continue without", the run still starts by default. You get a warning for each item, and the steps that need it fail when they run. With `--prerequisite-unresolved fail` (or `workflows.prerequisites.unresolved: "fail"`), the run stops before any agent starts. The report says which of these applies. When every check is satisfied, **Enter** starts the workflow. With `--check-prerequisites`, the report is the whole result and the only choice is **Close**.

#### Branch and worktree names

When an interactive run is about to create a branch and worktree (`--worktree`, or a mode that implies one such as `--yolo`, `--auto` or `--dynamic`, and every repository of a [named project](#project-worktrees)), the report always opens with a **Branch and worktree names** block, even when every check is satisfied. For each repository it lists the branch, the worktree folder and the full destination path:

```text
Branch and worktree names
  api (primary)
    branch    awman/ENG-123-fix-login-timeout
    worktree  awman-ENG-123-fix-login-timeout
    path      ~/.awman/worktrees/api-3fa91c2e/awman-ENG-123-fix-login-timeout
  web
    branch    awman/ENG-123-fix-login-timeout
    worktree  awman-ENG-123-fix-login-timeout
    path      ~/.awman/worktrees/web-9be04d17/awman-ENG-123-fix-login-timeout
```

The names are built from the work item's identifier and title, else the workflow file's name, using your [naming settings](07-configuration.md#branch-and-worktree-names). In a project, every repository is suggested the same name; the project's name is not part of it. Under the checks the choices are:

- **Enter** accepts every name as shown and continues: it configures the missing prerequisites, or starts the workflow when none is missing. You are never asked about names one by one, so accepting the defaults takes no editing.
- **n to edit branch/worktree names** opens one editor for all repositories.
- **Esc** or **q** cancels. Nothing is written, built, committed or created until you accept the review.

**The editor** is a single scrollable list. Each repository has a **Branch** and a **Worktree** field, followed by its read-only parent folder and destination path. ↑/↓ (or `j`/`k`) move between fields, **PgUp/PgDn** scroll long values and paths without changing the selection, and **Home/End** jump to the first or last field. **Enter** edits the selected field with its text already filled in, **Enter** again saves it, and **Esc** drops that edit. **d** (or **Esc** when not editing) returns to the review, which now marks the changed values `(edited)`. Pressing **n** again reopens the editor where you left it, with your edits kept. The TUI, the CLI and a CLI relayed through a daemon offer the same editor.

- **Typed values are used exactly as typed.** awman does not slugify them or add your prefix. A value Git or the file system cannot accept (a branch containing `..`, a leading `-` or a space, a folder name with `/`) is refused with a message for that field and repository; fix it or press Esc.
- **Editing a branch updates the suggested worktree folder** for that repository until you edit the folder yourself. The folder is the branch with `/` replaced by the part separator, so it is never a nested directory.
- **Fixed names are read-only.** A branch you gave with `--branch`, a pull request's own head branch, and a worktree that already exists are shown as given, labelled `explicit`, `pull request head` or `reused`. A workflow's `checkout_create_branch` value is used as written.
- **Taken names are warned about.** If a branch, worktree or folder already uses a suggested name, the review shows a warning that names what it conflicts with, and the field already holds the next free name with a numeric suffix (`…-2`, `…-3`). awman never reuses, resets or overwrites the other branch or folder.
- **A name claimed late** (for example another process creates the branch while you answer prerequisite questions) returns you to the same review with your draft kept, an error on that field and the available alternative to accept or change. awman never swaps in a different name silently, and prerequisite questions you already answered are not asked again; the action reads **Retry checkout creation**.

Runs with nobody at the keyboard (`--headless`, `--json`, the API, queues, squad and worker runs) never show the review. They take the suggested name, or the next free numeric suffix when it is taken, and report the branch and path they used. `--check-prerequisites` lists the planned names and changes nothing.

Repo-local Git identity is preferred: it follows the repository/worktree and avoids exposing your global identity to a container. Host identity use requires an explicit choice. For SSH, a key mount is read-only; the private key itself is not copied into the workflow configuration.

A fixed identity granted by the prerequisite policy is supplied to each
workflow agent and phase container as Git author and committer environment, as
well as to awman's leftover commit. An agent can still choose a different
author by passing `git commit --author`; awman does not rewrite that commit.

Use `--check-prerequisites` with `exec workflow` to run the checks and display their report without starting the workflow. Exit code `0` means every check is satisfied; `1` means a check is missing, awaiting consent, or unknown. Dynamic workflow checks happen before the leader as well. See [Dynamic Workflows](06-dynamic-workflows.md#workflow-prerequisites).

### Setup step types

Setup steps are defined in a `[[setup]]` (TOML) or `setup:` (YAML) array. Each step has a `type` field and type-specific fields:

| Type | Fields | Description |
|------|--------|-------------|
| `clone_repo` | `url` (string, required), `branch` (string, optional), `into` (string, optional), `conflict_mode` (string, optional) | Clone a repository. `branch` checks out a specific branch. `into` specifies the target directory (relative to workdir); omit to use the repo name. `conflict_mode` controls what happens when the target directory already contains a clone of the same URL: `skip` (default) logs that the repo is already cloned and succeeds without re-cloning, `replace` deletes the existing clone and clones a fresh copy, and `error` fails the step. A target directory occupied by anything other than a clone of the same URL always fails the step, regardless of mode. Useful for cloning additional repos needed by the workflow (for the primary repo, use the session's `repo_url` and `branch` fields instead). |
| `checkout_create_branch` | `branch` (string, required), `base` (string, optional) | Check out an existing branch or create a new one. If `base` is specified, the branch is created from that ref. Attempts to fetch from the remote first; if unavailable or not configured, falls back to local creation. **Skipped when the workflow runs in an isolated worktree** (`--worktree`, or implied by `--yolo`/`--dynamic`): the run is already on its own branch, so awman skips the step with a warning instead of failing. |
| `pull_branch` | `remote` (string, optional), `branch` (string, optional) | Pull the latest changes from a remote branch. Equivalent to `git pull <remote> <branch>`. Omit both to use `git pull` with defaults. |
| `run_shell` | `command` (string, required), `env` (object, optional) | Execute a shell command. `env` is an optional object of environment variables to inject (`{"KEY": "value"}`). |
| `run_script` | `path` (string, required), `env` (object, optional) | Execute a shell script file (relative to the workdir). `env` is an optional object of environment variables. |
| `poll_ci` | `interval_secs` (integer, optional, default 30), `max_retries` (integer, optional, default 10) | Wait for GitHub Actions CI on the current HEAD commit to pass. See [Polling CI status](#polling-ci-status). |

When `clone_repo.into` is omitted, the clone directory uses the repository's
URL basename without `.git`, following the same naming rules as remote
sessions. Unsafe or oversized names receive a hash suffix. An explicit `into`
path is used as written. The conflict check and clone always use the same
destination.

Example TOML setup:

```toml
[[setup]]
type = "checkout_create_branch"
branch = "feature/my-feature"
base = "main"

[[setup]]
type = "run_shell"
command = "npm install"

[[setup]]
type = "run_shell"
command = "npm run build"
```

Example YAML setup:

```yaml
setup:
  - type: checkout_create_branch
    branch: feature/my-feature
    base: main
  - type: run_shell
    command: npm install
  - type: run_shell
    command: npm run build
```

### Polling CI status

Both setup and teardown phases can include a `poll_ci` step to wait for GitHub Actions CI to reach a terminal state (success, failure, or timeout). This is useful for workflows that push code and need to verify that CI passes before proceeding.

**How it works:**

1. `poll_ci` reads the current branch and HEAD commit
2. Every `interval_secs`, it fetches the GitHub Actions runs for that commit on that branch
3. The step succeeds when CI passes and fails when CI fails, or when no result arrives within `max_retries` attempts
4. Each attempt is reported (`attempt N/M`) so you can follow progress

**Configuration:**

```toml
[[setup]]
type = "poll_ci"
interval_secs = 60
max_retries = 15
```

```yaml
setup:
  - type: poll_ci
    interval_secs: 60
    max_retries: 15
```

| Field | Type | Default | Description |
|-------|------|---------|-------------|
| `interval_secs` | integer | 30 | Number of seconds to wait between polling attempts. |
| `max_retries` | integer | 10 | Maximum number of polling attempts before timing out. Total maximum wait time = `interval_secs × max_retries`. |

**Authentication:**

`poll_ci` runs on the host (not in a container) and queries the GitHub Actions REST API for the `origin` remote. It authenticates with, in order:

1. **A token granted for this run** — a selected `GH_TOKEN` or `GITHUB_TOKEN`, a pasted token, or one from the configured `acquire` command.
2. **Your host `gh` login** — when no token was granted and `origin` is on `github.com`, awman borrows the token of an authenticated host `gh`. GitHub Enterprise hosts always need an explicit token grant.

If neither is available, the prerequisite check reports the missing credential before the workflow starts. Tokens are redacted from workflow output. See [Workflow prerequisite checks](#workflow-prerequisite-checks) and [Configuration](07-configuration.md#workflow-prerequisites).

**Handling missing or multiple CI runs:**

Only runs for the current HEAD commit count. Runs for earlier commits on the branch are ignored, so a previous commit's failure is never reported as this commit's result. If the branch was just pushed and GitHub hasn't created a run for HEAD yet, the poll keeps waiting for the first 3 attempts, then fails with "no CI run found for this branch/commit".

When a commit has several runs:

- For each workflow and trigger (`push`, `pull_request`, ...), only the newest run counts, so a successful re-run replaces an earlier failure.
- A cancelled run is ignored when another run of the same workflow for this commit was not cancelled. This is what a concurrency group with `cancel-in-progress` does when a push and a pull request trigger the same workflow.
- Any other failed, timed-out or cancelled run fails the step.

**Fixing CI failures with `on_failure`:**

When `poll_ci` fails because CI failed, awman fetches the failed jobs, their failed steps and the last 150 log lines of each (up to 3 jobs), and puts them in the failure file the `on_failure` agent reads (see [Step remediation](#step-remediation-with-on_failure)).

For a teardown `poll_ci`, after each agent attempt awman re-runs the teardown's earlier `commit_changes` and `push_branch` steps, with the same credentials they had the first time, and only then polls CI again. The fix commit names the jobs it fixes: a `commit_changes` message of `Implement 0014` becomes `Implement 0014: fix CI jobs lint, test` (or `Implement 0014: fix CI` when the failed jobs could not be fetched). Put both steps before `poll_ci`; if no `push_branch` step precedes it, awman warns that a fix cannot reach CI.

```toml
[[teardown]]
type = "commit_changes"
message = "Implement feature"

[[teardown]]
type = "push_branch"

[[teardown]]
type = "poll_ci"
interval_secs = 60
max_retries = 20
[teardown.on_failure]
prompt = "CI failed. Read the failure file, fix the root cause, and run the failing check locally. Do not push; awman commits and pushes your fix."
max_attempts = 2
```

### Step remediation with `on_failure`

Any setup or teardown step can include an optional `on_failure` block that automatically launches an agent to fix problems when the step fails. After the agent runs, the failed step is retried. This enables self-healing workflows where transient or fixable failures are resolved without manual intervention.

**When it's useful:**

- A test suite fails with a fixable error (e.g., a race condition, a dependency issue, a broken assertion)
- Build commands fail and can be resolved by adjusting configuration or dependencies
- A CI check fails and you want to automatically push a corrective commit
- You want human-in-the-loop remediation without fully automating the fix (the agent does its best; humans verify the result)

**How it works:**

1. A setup or teardown step executes and fails (non-zero exit)
2. If the step has an `on_failure` block, awman launches a container with the configured agent and model
3. The agent runs the remediation prompt and has full access to the same workdir as the failed step
4. After the agent completes (regardless of success), the original step is retried
   - Under `--yolo` (and `--dynamic`, which implies it), and in any run nobody attends (`--headless`, the API, a worker or Squad), a remediation agent that stays open after its work gets the same countdowns as any other agent in the workflow:
     - **10 seconds** after it reports `done` or `idle`, once it has been seen working.
     - **60 seconds** after it reports `blocked`, when nobody attends the run.
     - **60 seconds** once it has been silent for 30 seconds, for an agent that does not report its status. This one needs `--yolo`: without it, an agent that works quietly is left to finish.
   - When a countdown expires, the agent is stopped and the step is retried. The retry decides whether the step passed, never the agent's report. awman waits for the agent to stop before it retries the step, so the step never runs alongside the agent.
   - Esc or Ctrl-W on a countdown cancels it and leaves the agent running, as does fresh output during a silence countdown or a `working` report during a completion countdown. Setup and teardown have no Workflow Control Board, so Ctrl-W at any other moment there does nothing: it neither opens a board nor cancels a countdown that starts later.
   - An attended run without `--yolo` starts no countdown: the agent stays open until you close it.
5. If the retry succeeds, the workflow continues; if the retry still fails and `max_attempts` is exhausted, the step is marked failed and the phase continues (or stops, if the step sets `abort_on_failure`)

**What you see in the TUI.** The terminal window follows the work: the failed setup or teardown shell's output stays visible until the step fails, its window then closes, and the remediation agent opens its own window. When the agent exits, the retry opens a fresh, titled window for the shell. A countdown dismissed during one attempt does not carry into the next; each attempt starts with its own state.

No remediation agent starts once the run has been cancelled.

**Configuration:**

```toml
[[setup]]
type = "run_shell"
command = "npm test"
[setup.on_failure]
prompt = "The test suite failed. Review the output above and fix any issues."
max_attempts = 2
```

```yaml
setup:
  - type: run_shell
    command: npm test
    on_failure:
      prompt: |
        The test suite failed. Review the output above and fix any issues.
      max_attempts: 2
```

| Field | Type | Required | Default | Description |
|-------|------|----------|---------|-------------|
| `prompt` | string | yes | — | The prompt sent to the remediation agent. Should include context about the failure and guidance for fixing it. |
| `agent` | string | no | Inherited from workflow | The agent to use for remediation. If omitted, uses the workflow's `agent`, then the `--agent` flag or configured default agent, then `claude`. |
| `model` | string | no | Inherited from workflow | The model to use for remediation. If omitted, uses the workflow's default model or the `--model` flag value. |
| `max_attempts` | integer | yes | — | Maximum number of remediation and retry cycles before the step fails permanently. Must be ≥ 1. |

**Automatic failure output capture:**

When a **setup** or **teardown** step's `on_failure` remediation agent launches, awman automatically captures the failed command's full stdout and stderr and writes it to a file the agent can read — you don't need to describe the failure yourself or paste logs into `prompt`:

- If the workflow has a writable `context(workflow)` overlay active (see [Overlays](08-overlays.md)), the file is written into that shared directory and shows up in the agent's container at `/awman/context/workflow/setup-failure-<step-name>.txt` or `/awman/context/workflow/teardown-failure-<step-name>.txt`, depending on which phase the step belongs to.
- Otherwise, awman creates a dedicated directory for this workflow run and mounts it read-only in the remediation agent's container at `/awman/remediation/setup-failure-<step-name>.txt` or `/awman/remediation/teardown-failure-<step-name>.txt`.
- The step name is sanitized into a safe filename (special characters become `-`), so a setup step and a teardown step that share a name never collide.
- The file looks like:

  ```
  === FAILED COMMAND: cargo test ===

  --- STDOUT ---
  ...output, or "(empty)" if the command wrote nothing...

  --- STDERR ---
  ...output, or "(empty)" if the command wrote nothing...
  ```

  Output is capped at the last 100 KB per stream; anything beyond that is dropped with a truncation notice so a runaway command can't bloat the agent's context.
- awman automatically prepends a note to the top of the remediation prompt telling the agent whether it's the failed setup step or the failed teardown step, where the file is, and to read it before attempting a fix — you don't need to reference the path in your own `on_failure.prompt`. You're still free to point at it explicitly for emphasis, e.g.:

  ```toml
  [teardown.on_failure]
  prompt = "Read the captured stdout/stderr file first, then fix the root cause of the failure — don't just retry blindly."
  max_attempts = 2
  ```
- If the same step fails again on a later retry attempt, the file is overwritten with that attempt's output, so the agent always sees the most recent failure, not a stale one.

**Full example with custom agent and model:**

```toml
[[teardown]]
type = "run_shell"
command = "cargo test"
[teardown.on_failure]
prompt = """
The test suite failed. Analyze the error output and:
1. Check for flaky tests (retry them first)
2. Fix any broken assertions or logic errors
3. Update dependencies if needed
Re-run `cargo test` to verify your fixes work.
"""
agent = "claude"
model = "claude-opus-4-6"
max_attempts = 3
```

```yaml
teardown:
  - type: run_shell
    command: cargo test
    on_failure:
      prompt: |
        The test suite failed. Analyze the error output and:
        1. Check for flaky tests (retry them first)
        2. Fix any broken assertions or logic errors
        3. Update dependencies if needed
        Re-run `cargo test` to verify your fixes work.
      agent: claude
      model: claude-opus-4-6
      max_attempts: 3
```

**Combining `on_failure` with `abort_on_failure`:**

If a step has both `abort_on_failure = true` and an `on_failure` block, the remediation loop runs first. Only after all `max_attempts` are exhausted (and the step still fails) does the workflow abort.

```toml
[[setup]]
type = "run_shell"
command = "critical-build-step"
abort_on_failure = true
[setup.on_failure]
prompt = "The build step failed. This is critical; fix it."
max_attempts = 2
```

```yaml
setup:
  - type: run_shell
    command: critical-build-step
    abort_on_failure: true
    on_failure:
      prompt: The build step failed. This is critical; fix it.
      max_attempts: 2
```

**Best practices:**

- **Be specific in your prompt:** The failed command's stdout/stderr is captured automatically for both setup and teardown steps (see above), but the agent still benefits from you describing what a good fix looks like.
- **Keep `max_attempts` small:** Each attempt retries the full step, so 2–3 attempts is usually sufficient.
- **Use for fixable failures:** Remediation works best for transient issues, dependency problems, or test failures with clear causes. For structural errors, fail fast instead.
- **Combine with `poll_ci`:** A common pattern is a teardown that tries to fix code, commits, pushes, then polls CI to verify the fix worked.

**Example: self-healing CI workflow:**

```toml
title = "Implement, Test, and Self-Heal"

[[step]]
name = "implement"
prompt = "Implement the feature according to the spec."

[[teardown]]
type = "run_shell"
command = "cargo test"
[teardown.on_failure]
prompt = "Tests failed. Fix the implementation to make them pass."
max_attempts = 2

[[teardown]]
type = "commit_changes"
message = "Implement feature"

[[teardown]]
type = "push_branch"

[[teardown]]
type = "poll_ci"
interval_secs = 60
max_retries = 20
```

```yaml
title: Implement, Test, and Self-Heal

steps:
  - name: implement
    prompt: Implement the feature according to the spec.

teardown:
  - type: run_shell
    command: cargo test
    on_failure:
      prompt: Tests failed. Fix the implementation to make them pass.
      max_attempts: 2
  - type: commit_changes
    message: Implement feature
  - type: push_branch
  - type: poll_ci
    interval_secs: 60
    max_retries: 20
```

In this workflow:
1. The implementation step writes code
2. Tests run; if they fail, an agent attempts to fix the code, then tests are re-run
3. If tests pass (either on first run or after remediation), changes are committed and pushed
4. CI is polled to verify the pushed code passes the remote CI pipeline

### Teardown step types

Teardown steps are defined in a `[[teardown]]` (TOML) or `teardown:` (YAML) array. Each step has a `type` field and type-specific fields:

| Type | Fields | Description |
|------|--------|-------------|
| `run_shell` | `command` (string, required), `env` (object, optional) | Execute a shell command. |
| `run_script` | `path` (string, required) | Execute a shell script file (relative to the workdir). Unlike the setup form, a teardown `run_script` has no `env` field; use `run_shell` if the script needs variables. |
| `commit_changes` | `message` (string, required), `add_all` (boolean, optional, default `true`) | Commit the agent's work. By default changes are staged with `git add -A`, following the repository's Git ignore rules. Set `add_all = false` to commit only what is already staged. If there is nothing to commit (for example, the agent already committed its own work), the step succeeds and says so, so the following push and pull request steps still run. |
| `push_branch` | `remote` (string, optional), `branch` (string, optional) | Push the current branch to a remote and set it as the upstream (`git push -u`). `remote` defaults to `origin` and `branch` to the current branch (`HEAD`), so omitting both runs `git push -u -- origin HEAD`. The branch field accepts a branch name, not options or force refspecs. |
| `create_pull_request` | `title` (string, optional), `body` (string, optional), `base` (string, optional) | Create a pull request with `gh pr create` in the base container image (which must contain `gh`). `base` sets the branch the PR targets. Without a `title`, a run uses the work item title, or `Implement work item <key>` if the work item has no title (otherwise `Automated PR`); without a `body`, it uses the work item's `Summary` section. If a preceding `push_branch` fails, this step is skipped. GitHub indexes a push a moment after it arrives; if `gh` reports only "No commits between" the base and the branch, awman retries up to four times (about 30 seconds). An invalid or missing head or base ref fails immediately. |
| `poll_ci` | `interval_secs` (integer, optional, default 30), `max_retries` (integer, optional, default 10) | Wait for GitHub Actions CI on the current HEAD commit to pass. See [Polling CI status](#polling-ci-status). |

If any teardown step is `commit_changes`, awman checks the identity available in the repository or worktree before starting. A complete repo-local identity is used as-is. If it is incomplete, awman offers choices in an interactive run, including entering an identity for this run or allowing the host-global identity for this run. No global Git config is changed. Headless runs need a complete repo-local identity or an explicit `--prerequisite-identity` choice.

Example TOML teardown:

```toml
[[teardown]]
type = "run_shell"
command = "npm test"

[[teardown]]
type = "commit_changes"
message = "automated changes"

[[teardown]]
type = "create_pull_request"
title = "feat: automated implementation"
body = "This PR was created automatically by an awman workflow."
base = "main"
```

Example YAML teardown:

```yaml
teardown:
  - type: run_shell
    command: npm test
  - type: commit_changes
    message: "automated changes"
  - type: create_pull_request
    title: "feat: automated implementation"
    body: "This PR was created automatically by an awman workflow."
    base: main
```

### Teardown on failure

By default, teardown is skipped if the workflow fails. To run it anyway (for example, to clean up partial artifacts), set `teardown_on_failure = true` at the top level. A step that fails with `abort_on_failure` in setup or the main steps skips teardown even then.

```toml
title = "implement-feature"
teardown_on_failure = true

# steps, setup, teardown defined below...
```

If a teardown step fails, the error is logged and the next teardown step runs (best-effort cleanup), unless the failed step sets `abort_on_failure`, which stops the rest of teardown. When the main steps succeeded but a teardown step failed, the run ends with "workflow completed but teardown failed": the CLI exits `1` and the API reports the command as an error with phase status `teardown_failed`.

Before teardown starts, awman re-checks the [workflow prerequisites](#workflow-prerequisite-checks) without prompting: a granted environment variable may have gone, and a token `acquire` command configured with `refresh: "beforeTeardown"` runs again. Anything now missing becomes one warning rather than a failure in each step that needs it.

### Teardown on cancel

When an API client [cancels a running command](09-api-and-remote-mode.md#cancel-a-command), the workflow stops, and teardown still runs so cleanup steps are kept. The publishing steps `push_branch`, `create_pull_request` and `poll_ci` are skipped, and no `on_failure` retry or remediation is started. The command ends `cancelled` with exit code 130. If awman could not confirm that an agent stopped, teardown is skipped too: the agent may still be changing the workspace, and the warning names its step and container. The daemon keeps that teardown and runs it at its next start.

### Workspace exclusions and containers

With [workspace exclusions](07-configuration.md#workspace-exclusions), an excluded directory such as `app/node_modules` starts empty in every container and is discarded when that container exits. A workflow step that installs dependencies therefore cannot hand them to the next step: separate steps, retries and a fresh container for a later step all start empty. Other edits, including lockfile changes, stay in the shared checkout as usual.

Run the install and the tests in the same container: put them in one step prompt (`run npm ci in app, then npm test`), or use the **↓** [same-container](#next-step-same-container) action, which sends the next prompt to the container that is still running. A setup command step that installs dependencies does not help a later agent step.

If the selected runtime cannot enforce an applicable rule, the workflow is refused before the step starts. The runtime and path are in the message.

### Container execution model

Every setup and teardown step that runs a command (every step type except `poll_ci`, which awman runs itself) gets its own container from the base image, with the session workdir mounted and only that step's overlays applied. How that container runs depends on where you started the workflow:

**Interactive (TUI, or CLI on a terminal):**
1. The step's command is the container's only process, and the container runs in the foreground attached to a terminal — exactly like an agent step's container
2. In the TUI, the container window opens and shows the command's live output; in the CLI, the output appears directly in your terminal. You can type into it, so a command that asks a question (a confirmation prompt, a passphrase) can be answered
3. When the command exits, the container exits and is removed. In the TUI the container window closes, leaving the summary bar
4. All of the command's output is also recorded, so a failing step's [`on_failure` agent](#step-remediation-with-on_failure) still gets it in its failure file. A terminal merges a command's stdout and stderr into one stream, so the whole transcript appears under `STDOUT` and `STDERR` reads `(empty)`; color codes are stripped

**Headless (`--headless` CLI, the API server, and squad), and any run holding a token grant:**
1. awman starts a background container, runs the step's command in it with no terminal attached, then removes the container
2. Each line of output is redacted, then streamed as it's printed: in the TUI into the step's container window (which closes when the step ends), in the CLI to your terminal, and in the API/squad event stream
3. stdout and stderr are captured separately for the `on_failure` failure file

In both modes:
- If a setup step fails with `abort_on_failure`, neither the main steps nor teardown run. A setup step that fails without it is recorded, and the run continues
- Teardown runs after all main steps complete; if `teardown_on_failure = false` and the workflow failed, teardown is skipped entirely

All environment variables configured for the project (via overlays, config, or per-step `env` fields) are inherited by both setup and teardown containers, just as they are for main workflow steps.

A step that holds a credential grant (for example `push_branch` or `create_pull_request` with a token or SSH key) also gets awman's own Git and `gh` settings: `GIT_CONFIG_GLOBAL`, `GIT_CONFIG_SYSTEM`, `GIT_CONFIG_NOSYSTEM`, the `GIT_CONFIG_COUNT`/`GIT_CONFIG_KEY_n`/`GIT_CONFIG_VALUE_n` credential helper, `GIT_DIR`, `GIT_WORK_TREE`, `GIT_TERMINAL_PROMPT`, `GH_PROMPT_DISABLED`, `GH_REPO` and `GH_HOST`. They keep the step's Git transport isolated from the checkout's own configuration, so an overlay `env()` value or a step `env` entry with one of these names is ignored for that step.

After such a setup step, awman copies its Git changes (new commits, refs, `HEAD` and the index) back to your repository. It will not overwrite a change made while the step ran: if the index or `HEAD` changed in the meantime, or another Git process holds `index.lock` or `HEAD.lock`, nothing is updated apart from unreferenced objects. The step output then says `setup step Git changes were not published to the repository`, followed by the reason, and a step that had otherwise succeeded fails. Wait for the other Git command to finish and run the workflow again. If a lock file remains and no Git process is running, remove it yourself; awman never deletes another process's lock.

### Remote sessions and setup/teardown

For `type: remote` API sessions, the repository is already cloned and the branch is checked out by awman at session creation time — the session's working directory points to a fresh clone before any setup steps begin. A `clone_repo` setup step is therefore redundant for provisioning the primary repo and should not be used for that purpose. It remains valid for cloning *additional* repositories needed by the workflow into subdirectories.

### Idempotency

If a workflow is interrupted mid-setup or mid-teardown and then resumed, the full setup or teardown phase is re-run from the beginning. Setup steps should be written to be idempotent — i.e., they should succeed whether or not they have been run before:

- Use `git clone <url> || true` if the directory might already exist
- Use `checkout_create_branch` instead of raw `git checkout -b` (it handles existing branches automatically)
- Ensure package manager commands (`npm install`, `pip install`) are idempotent
- For custom scripts, make them idempotent by checking preconditions

### Base image and `gh` CLI

Install tools used by shell steps in the selected setup's `Dockerfile.dev`
and put them on its `ENV PATH`. Enabling the builtin image builder rebuilds
that recipe; it does not infer packages from shell commands. A second bound
repository does not supply its own toolchain to the shared phase image.

If your teardown includes a `create_pull_request` step, the base container image **must have the GitHub CLI (`gh`) installed**. awman checks this before the workflow starts and reports how to add the missing tool to your base image. By default, the base image is the project's `Dockerfile.dev`.

### Complete example: setup + steps + teardown

This example shows a full workflow that creates a branch, installs dependencies, runs implementation and review steps, then commits, pushes, and opens a PR:

```toml
title = "Implement and Ship"
teardown_on_failure = false

[[setup]]
type = "checkout_create_branch"
branch = "feature/{{work_item_number}}"
base = "main"

[[setup]]
type = "run_shell"
command = "cargo fetch"

[[step]]
name = "implement"
model = "claude-opus-4-6"
prompt = """
Implement work item {{work_item_number}} according to the spec.
"""

[[step]]
name = "review"
depends_on = ["implement"]
prompt = """
Review the changes for correctness and style.
"""

[[teardown]]
type = "run_shell"
command = "make test"

[[teardown]]
type = "commit_changes"
message = "Implement {{work_item_number}}"

[[teardown]]
type = "push_branch"

[[teardown]]
type = "create_pull_request"
title = "Implement {{work_item_number}}"
body = "Automated PR from awman workflow."
base = "main"
```

The equivalent YAML:

```yaml
title: Implement and Ship
teardown_on_failure: false

setup:
  - type: checkout_create_branch
    branch: "feature/{{work_item_number}}"
    base: main
  - type: run_shell
    command: cargo fetch

steps:
  - name: implement
    model: claude-opus-4-6
    prompt: |
      Implement work item {{work_item_number}} according to the spec.
  - name: review
    depends_on: [implement]
    prompt: |
      Review the changes for correctness and style.

teardown:
  - type: run_shell
    command: make test
  - type: commit_changes
    message: "Implement {{work_item_number}}"
  - type: push_branch
  - type: create_pull_request
    title: "Implement {{work_item_number}}"
    body: Automated PR from awman workflow.
    base: main
```

### Template variables

Template variables are substituted in step `prompt` values and in the string fields of setup and teardown steps (commands, paths, branches, messages, titles and so on). `type`, `env` values and numeric fields are used as written.

| Variable | Replaced with |
|----------|--------------|
| `{{work_item_number}}` | Zero-padded four-digit number when available (e.g. `0027`); a Linear identifier (e.g. `ENG-123`) for Linear items |
| `{{work_item}}` | Bare numeric work item number (e.g. `27`); otherwise the stable work item key |
| `{{work_item_content}}` | Full text of the work item Markdown file |
| `{{work_item_section:[Name]}}` | Content of the named `## Name` section from the work item file (case-insensitive heading match, trailing colons stripped) |

When a work item is supplied, its content and available number or identifier are substituted for these variables. Without an item, `{{work_item*}}` placeholders are replaced with empty strings and a warning is emitted. A reference that does not resolve is an error; awman does not continue with an empty substitute.

A section that the work item does not have is replaced with an empty string. Any other `{{...}}` text is left as written.

**Examples across workflow phases:**

```toml
# Setup — branch name derived from work item
[[setup]]
type = "checkout_create_branch"
branch = "feature/{{work_item_number}}"

# Step — prompt references work item content
[[step]]
name = "implement"
prompt = "Implement {{work_item_number}}: {{work_item_section:[Summary]}}"

# Teardown — commit message and PR title include work item number
[[teardown]]
type = "commit_changes"
message = "Implement {{work_item_number}}"

[[teardown]]
type = "create_pull_request"
title = "feat: {{work_item_number}}"
body = "{{work_item_section:[Summary]}}"
```

---

## Multi-agent workflows

Each step in a workflow can run in a different agent's container by adding an `agent` key to the step.

```toml
[[step]]
name = "plan"
prompt = "Produce an implementation plan."

[[step]]
name = "implement"
depends_on = ["plan"]
agent = "codex"
prompt = "Implement the plan from the previous step."

[[step]]
name = "review"
depends_on = ["implement"]
agent = "claude"
prompt = "Review the implementation for correctness and style."
```

```yaml
steps:
  - name: plan
    prompt: Produce an implementation plan.
  - name: implement
    depends_on: [plan]
    agent: codex
    prompt: Implement the plan from the previous step.
  - name: review
    depends_on: [implement]
    agent: claude
    prompt: Review the implementation for correctness and style.
```

A step without an `agent` field uses, in order: the workflow's top-level `agent`, the `--agent` flag, the repo config's `agent`, then the global default agent. `--agent` never overrides a step (or workflow) that names its own agent.

### Agent images

Every agent a workflow uses needs its image. Agent images are checked together with the workflow's credentials, Git requirements and container tools in one prerequisite review before any agent starts. Static workflows check only their resolved step agents. Dynamic workflows check the leader and all agents available to it before the leader starts.

The run keeps the agent definitions it admitted before preparation. Editing a definition during prerequisite review or while a dynamic leader runs applies to a later invocation; image preparation and the current run's steps keep the admitted version.

Continuing the prerequisite review prepares the listed missing or stale images. For Docker and Apple Containers, the review checks the effective agent Dockerfile and its parent project image, so a pending rebuild is shown before you continue. awman writes a missing agent Dockerfile from its definition and builds the image. The project image must already be available; otherwise run `awman ready --build` first. Headless runs apply their mode's agent-setup defaults. A missing image must be prepared successfully. If refreshing an installed image fails, awman warns and retains the old image; the final report keeps the unresolved freshness status. See [Keeping images fresh](11-runtimes.md#keeping-images-fresh-docker-and-apple-containers).

There is no separate agent-image setup dialog or image-build pass after the leader. To change an agent, update the workflow's agent selection before starting. `--check-prerequisites` includes image readiness in the report without building or importing anything.

**Builtin runtime.** Images requiring preparation appear in the combined workflow prerequisite review. Continue to prepare them before an agent starts, or abort. With `runtime.builtin.builder.enabled: true` and a compatible local Docker or Apple Containers source, awman checks source image inputs and builds missing or stale base and agent images, then imports. The review also identifies images needing import because their source changed or a successful build is awaiting import. Headless CLI, API, worker leases and squad do this automatically without an interactive choice. `--check-prerequisites` remains read-only: it never writes Dockerfiles, builds or imports. Dynamic runs prepare the leader and offered agents together before generation; the generated workflow may only use that prepared scope.

Installed images are not rebuilt by preflight; use `awman ready --build` to refresh them. Preflight can re-acquire an installed image when its configured source changes, and retains Apple missing-content repair. With the builder disabled or an incompatible source, normal import behavior and configuration hints still apply. Build progress is reported during the solve; failures include the last build-output lines and stop the workflow.

A step that runs an agent other than the repo's default one stops when `runtime.builtin.imageSource` names a single image (an archive, or a fixed `reference`): give that agent its own `runtime.builtin.images` entry. In a worktree, the repo's `runtime.builtin` settings, default `agents.default` and `workItems` settings come from the checkout you launched from, not the worktree's commit. Setup and teardown steps use the imported agent image of the configured agent, or an explicit `runtime.baseImage`, which must already be imported. See [Runtimes: Builtin microVM](11-runtimes.md#builtin-microvm-experimental).

### Unknown agents

An unknown agent name in an `agent` field is caught at parse time, before any container runs, and exits with a list of valid options.

### Planning, read-only and profile settings

`exec workflow --plan` starts **every agent step** in that agent's native plan mode
(the table in [`--plan`](03-agent-sessions.md#--plan)); it does not change the
workspace mount. Use `read_only_workspace = true` on a step (or
`--read-only-workspace` on the command) for a runtime-enforced read-only checkout; the
two are independent and can be combined. A step that cannot start in its plan mode —
a custom agent with no plan delivery, or a route that cannot carry it — fails the
workflow's preflight before any setup, worktree or step runs, rather than running that
step with write access. An explicit `--plan` with `--auto` or `--yolo` is a conflict;
a yolo or auto level that only came from defaults is dropped for `--plan` steps, with a
notice. `--plan` is not allowed to mix with a step's own provider selector in
`agents.flags`/`--agent-flag` that picks a different mode (`agent_mode_conflict`).

Every agent a workflow can launch — each step and each `on_failure` agent — is
checked against these rules before any setup, worktree or step runs, the same way
`chat` checks one agent. That includes the permission modes: `aw` steps refuse `--plan`,
and an `--auto` or `--yolo` you pass yourself is refused when a step's agent has no
equivalent (see [Permission modes](03-agent-sessions.md#permission-modes)). A step
whose agent cannot honour a *defaulted* mode runs without it, with a warning. If a step uses
`aw` with a [manifest that needs approval](03-agent-sessions.md#approving-a-manifest), an
interactive run shows the review before it builds images, and an unattended one fails.

Antigravity steps need its first-run setup (theme and data use) completed before they
run unattended. awman copies the setup you finished on your host, or the saved state of
the step's settings profile, into the step's private settings. When setup is known to be
incomplete for the default Google sign-in, a step that is not `--headless` fails with
`antigravity_setup_required` before its task is delivered, the workflow records it as a failed step, and the command exits with code 2. Nothing
answers the setup screens for you. Headless steps are
not checked this way. Complete setup and retry; see
[First-run setup](03-agent-sessions.md#first-run-setup-theme-and-data-use).

`--settings-profile NAME` applies to every step, scoped separately per provider, so a
Claude step and a Codex step each get their own profile named `NAME`. A step's
`settings_profile` overrides it. A profile serves one container at a time, so two steps
that can run at the same time (neither depends on the other, directly or through
other steps) must not use the same agent with the same profile. awman refuses such a
workflow before anything starts, naming both steps; add `depends_on` so they run in
order, or give one a different agent or `settings_profile`. With
`workflows.maxConcurrentSteps` set to 1 steps never overlap and the check does not
apply. In a dynamic workflow the leader receives the same error and repairs its
`workflow.toml`. A step's continuation container is never shared across
different profile scopes.

### Retired and custom agents in workflows

`gemini` is not a built-in agent. A workflow step, workflow-level `agent`, or
`agents.default` that selects `gemini` with no custom agent of that name fails before
any step runs and names the migration: use the built-in `antigravity` agent or define
your own `gemini` [custom agent](15-custom-agents.md#example-gemini-cli). A custom agent
named `gemini` is an ordinary custom agent; no built-in is restored behind it.
A custom agent used with `--plan` must declare `[modes].plan` (or `plan_interactive`/`plan_headless`)
in its definition, see [Custom agents](15-custom-agents.md#modes-and-tools).


---

## Per-step model overrides

Each step in a workflow can run against a different model by adding a `model` key to the step.

```toml
[[step]]
name = "plan"
agent = "claude"
model = "claude-opus-4-6"
prompt = "Produce a detailed implementation plan."

[[step]]
name = "implement"
depends_on = ["plan"]
agent = "claude"
model = "claude-haiku-4-5"
prompt = "Implement the plan from the previous step."

[[step]]
name = "review"
depends_on = ["implement"]
prompt = "Review the implementation for correctness and style."
```

```yaml
steps:
  - name: plan
    agent: claude
    model: claude-opus-4-6
    prompt: Produce a detailed implementation plan.
  - name: implement
    depends_on: [plan]
    agent: claude
    model: claude-haiku-4-5
    prompt: Implement the plan from the previous step.
  - name: review
    depends_on: [implement]
    prompt: Review the implementation for correctness and style.
```

In this example, `plan` uses a large model for deep reasoning, `implement` uses a smaller model for routine code generation, and `review` inherits whatever model is in effect from the `--model` flag (or the agent's built-in default if no flag was passed).

### Model resolution order

For each step, awman resolves the effective model using this priority:

| Priority | Source | Applies when |
|----------|--------|-------------|
| 1 (highest) | Step's `model` field | The step explicitly declares a model |
| 2 | Workflow's top-level `model` field | The step has no `model` field |
| 3 | `--model` flag on the command line | Neither the step nor the workflow sets a model |
| 4 (lowest) | Agent built-in default | None of the above |

`--model` is only a default: it never overrides a step or workflow that sets its own model.

`agent` and `model` are independent overrides. A step can specify one, both, or neither. When both are present, awman resolves the agent first, then resolves the model.

### Output files in API workflows

When a workflow is run through the API server, each agent step can write
machine-readable results and generated files under `/awman/output`. The
directory is shared by every step in that command. If steps run in parallel,
write into a step-specific subdirectory to avoid collisions; for example, a
step named `tests` should use `/awman/output/tests/`. The API server lists and
serves these files through the [command outputs endpoints](09-api-and-remote-mode.md#list-and-retrieve-command-outputs).

This mount is provided to API-backed agent steps on runtimes with host directory
mounts (Docker, Apple Containers and builtin). Sandbox runtimes emit a warning
and omit the output path. CLI and TUI workflow runs do not mount `/awman/output`.

---

## Running a workflow

Large step prompts, including expanded work item contents, are delivered intact.
On Docker, Apple Containers and builtin, when a prompt is too large to pass as
a command-line argument, awman mounts it as a temporary read-only file and tells
the agent to read and follow the entire file. The agent may show that file read
as its first action. Its normal file-reading permissions still apply. Agents
that receive prompts through stdin or ACP keep those delivery methods.

### In the TUI

```
exec workflow aspec/workflows/implement-hard.toml --work-item 0027
```

The **Workflow Overview** appears, showing each step as a coloured box:

| Colour | Status |
|--------|--------|
| Grey / dim | Pending |
| Blue / bold | Running |
| Green | Done |
| Red / bold | Error |
| Yellow / bold | Stuck (no output for 30 s) |

When a step completes, a confirmation dialog appears. Press **Enter** or **y** to advance, **q** or **Esc** to pause.

### In command mode

```sh
awman exec workflow aspec/workflows/implement-hard.toml --work-item 0027
```

Between steps, awman prints the same Workflow Control Board the TUI shows, with the same labels, as a menu on stderr. Each choice has its own key (`>` next step in a new container, `v` next step in the same container, `^` restart, `<` back, `f` finish, `r` retry a failed parallel peer, `p` pause, `a` abort); a choice that cannot be taken now is listed with the reason instead of a key:

```
awman: Workflow Control: implement
  (Next: same container unavailable: next step uses a different agent)
  (Finish workflow unavailable: steps remain)
  [>] Next: new container
  [^] Restart current step
  [<] Cancel to previous step
  [p] Pause
  [a] Abort
  [Esc] Pause
choice [>/^/</p/a]:
```

Type a key, or its number in the list. Enter or Esc gives the board's dismissal: it keeps a still-running step running (`Dismiss`) and pauses otherwise. Anything else is asked again. Ctrl-C stops the command (exit 130) instead of choosing. When the next step is the only one left, awman first asks the short step-complete question (`[>] Advance to '<step>'`, `[W] Workflow control board`). A failed step's board is titled `Workflow Control — step failed` and lists the exit code and run time above the choices (see [When a step fails](#when-a-step-fails)).

### Flags

The main `exec workflow` flags (see the [Command Reference](14-command-reference.md#awman-exec-workflow) for the full list):

| Flag | Description |
|------|-------------|
| `--work-item <REF>` | Supply a local or external work item for [template variables](#template-variables). Bare values follow `workItems.source`; explicit local, GitHub, Linear and HTTP references select their source |
| `--agent <NAME>` | Default agent for steps that don't name one (a workflow-level `agent` takes precedence) |
| `--model <NAME>` | Default model for steps that don't set one (a workflow-level `model` takes precedence) |
| `--agent-flag=<ARG>` | Extra argument for the default agent's command, replacing its `agents.flags` entry. Repeatable |
| `-n, --headless` | Run each step's agent in print mode, and answer every prompt with its headless default |
| `--plan` / `--auto` / `--yolo` | [Permission mode](03-agent-sessions.md#permission-modes) for every step; `--plan` selects each agent's native plan mode only (see [Planning, read-only and profile settings](#planning-read-only-and-profile-settings)). `--auto` and `--yolo` imply `--worktree`; `--yolo` also auto-advances stuck steps |
| `--read-only-workspace` | Mount the workspace read-only for every agent step (not with `--dynamic`) |
| `--settings-profile <NAME>` | Retain private settings and history for each provider's steps; steps may override with `settings_profile` |
| `--overlay <SPEC>` | Apply overlay(s) to every step; see [Overlays](08-overlays.md). Repeatable. `--overlay 'docker()'` mounts the host Docker socket into each step's container (the removed `--allow-docker` flag); it warns before each step and is refused for read-only workspaces |
| `--worktree` | Run all steps in an isolated Git worktree — see [Worktrees](#worktrees) |
| `--on-existing-worktree <POLICY>` | `ask`, `resume`, `recreate` or `fail` when the run's worktree already exists |
| `--on-dirty-merge-target <POLICY>` | `ask`, `commit`, `stash` or `fail` for uncommitted changes in the merge target |
| `--on-merge-failure <POLICY>` | `ask`, `agent` or `keep` after a failed merge-back |
| `--dynamic` / `--leader <agent::model>` | Let a leader agent design the workflow; see [Dynamic Workflows](06-dynamic-workflows.md) |
| `--check-prerequisites` | Print the [prerequisite report](#workflow-prerequisite-checks) and exit without running |
| `--prerequisite-identity`, `--prerequisite-ssh`, `--prerequisite-token`, `--prerequisite-unresolved` | Answer prerequisite questions up front, for headless runs |
| `--json` | Print the workflow outcome and prerequisite report as JSON (implies `--headless`) |

### Worktrees

`--worktree` runs the workflow on its own branch in a worktree under
`~/.awman/worktrees/<repo-name>-<hash>/`, where `<hash>` is 8 hex characters
derived from the repository's full path. The hash in this parent directory
keeps two checkouts that share a folder name (for example two clones both
called `app`) apart; it is never part of the readable name.

The branch and the worktree folder inside that parent are named after the work,
using your [naming settings](07-configuration.md#branch-and-worktree-names).
With the defaults:

| Run | Branch | Worktree folder |
|---|---|---|
| Work item `ENG-123` "Fix login timeout" | `awman/ENG-123-fix-login-timeout` | `awman-ENG-123-fix-login-timeout` |
| GitHub issue 84 | `awman/84-fix-login-timeout` | `awman-84-fix-login-timeout` |
| Local work item `0042` "Tend the orchard" | `awman/0042-tend-the-orchard` | `awman-0042-tend-the-orchard` |
| Workflow file `plan.toml`, no work item | `awman/plan` | `awman-plan` |
| Nothing to name it after | `awman/work-item` or `awman/workflow` | `awman-work-item` or `awman-workflow` |

Titles become lowercase words, and names are shortened at a word boundary (about 100 characters in all). A name never contains a UUID, run ID, hash or the project's name. You review and can edit the names before anything is created; see [Branch and worktree names](#branch-and-worktree-names). If a name is already taken, awman suggests the same name with `-2`, `-3` and so on.

A run resumes the branch and worktree it was created with, whatever the work item's title, the project name or your naming settings are now. Branches and worktrees created by earlier versions are left where they are and are not found, migrated or resumed automatically; open that work yourself with `--branch <branch>` or `--worktree <name-or-path>` on [`chat` or `exec prompt`](03-agent-sessions.md#--branch---pr-and---worktree), or see the [v0.14.0 upgrade notes](releases/v0.14.0.md#upgrade-notes) for the older layouts.

If the worktree for a run already exists (for example after an interrupted run),
choose what happens with `--on-existing-worktree`:

| Value | Behaviour |
|-------|-----------|
| `ask` | Ask where the host can prompt. This is the default in the TUI and an interactive CLI. |
| `resume` | Continue in the existing worktree and branch. |
| `recreate` | Delete the worktree, delete its branch **and every commit on that branch**, then start fresh from `HEAD`. |
| `fail` | Stop with an error naming the worktree path and branch. Nothing is changed. |

The question is the same in the TUI and the CLI: `r` resumes and `n`
recreates; Esc (or an empty answer in the CLI) resumes, and Ctrl-C in the CLI
stops the command (exit 130).

When the flag is absent, the TUI and an interactive CLI ask, unless you have
accepted a workflow or dynamic-workflow resume, in which case the existing
worktree is reused without a second question. A piped or `--headless` CLI
run, and a squad task's run, resume. The API fails (see
[Existing worktrees](09-api-and-remote-mode.md#existing-worktrees)). An explicit
value always wins.

When awman removes a worktree but cannot delete its whole directory (for example because of read-only files in a dependency cache), it reports an error naming the path. Fix the cause and run [`awman clean`](13-cleaning-up.md#worktrees), which can finish removing that leftover.

`recreate` is destructive: unlike resuming, it discards the branch and any work
committed on it. If Git cannot delete the branch (for example, it is checked out
in another worktree), the run stops with Git's error and the branch is left
intact, together with the original checkout and its uncommitted files. Recreate also refuses a target that has been switched to a different branch.

Docker, Apple Containers and builtin keep the selected checkout writable for staging and commits, with best-effort protection for other worktrees. See [Git in agent containers](04-security-and-isolation.md#git-in-agent-containers). A run saved by an older awman is not resumed into a container created before this protection: stop and remove the old container and run again (the worktree and its branch are kept).

Host-side Git operations disable repository hooks, fsmonitor, signing, automatic maintenance and configured external content drivers (filters, diff and merge drivers). Git commands run by agents inside their containers retain their usual repository configuration.

### Worktree merge-back

When `--worktree` is active (including the worktree implied by `--yolo` or
`--dynamic`), the workflow runs on its own branch. After the workflow finishes,
awman checks the merge target (the checkout you started from) for staged,
unstaged, and untracked changes before merging the worktree branch back. Choose
what to do with a dirty target using `--on-dirty-merge-target` or
`worktree.onDirtyMergeTarget`:

- `ask` prompts you (`c` commit first, `s` stash, `a` or Esc abort); a headless
  host uses its own default (API: `fail`).
- `commit` commits all target changes before the merge.
- `stash` stashes tracked and untracked changes, then merges. awman reports the
  created `stash@{0}`; it does not automatically pop the stash. A target that
  holds a checked-out submodule or another Git repository is not stashed: awman
  keeps the worktree and asks you to stash or commit the changes yourself (see
  [Submodules and nested repositories](04-security-and-isolation.md#submodules-and-nested-repositories)).
- `fail` keeps the worktree and aborts the merge-back with a dirty-target
  error.

awman does not merge when your Git configuration asks for signature checks
(`merge.verifySignatures`, or `--verify-signatures` in
`branch.<name>.mergeOptions`), because awman does not check signatures. It
stops with an error before it changes the target; merge the kept branch
yourself. The same applies when awman fast-forwards a reused worktree or
merges `merge_refs` into a session's branch.

awman needs Git 2.38 or newer on the host to merge. With an older version, it
names the version it found, changes nothing, and keeps the worktree; everything
else works with the version named in
[Host-side Git](04-security-and-isolation.md#host-side-git).

Apart from the points below, a merge gives the same commit and files as
`git merge`: one `Implement <branch>` commit in squash mode; otherwise a
fast-forward if possible, or else a merge commit `Merge <branch>`.

- `branch.<name>.mergeOptions`, `merge.autoStash` and `pull.twohead` have no
  effect. `merge.ff` still has, except in squash mode: `false` always makes a
  merge commit, and `only` stops a merge that is no fast-forward.
- If a tag has the same name as the branch, awman merges the branch.
- A submodule that moved on only one side gets its new commit in the merge. The
  files in its directory stay as they are, and awman says so; run
  `git submodule update` to check the new commit out. A submodule that moved to
  different commits on both sides is always a conflict, also when one commit
  contains the other: awman does not read the submodule's history.
- Rules for merging files, such as `merge=union`, come from the
  `.gitattributes` files that the target has committed, and from
  `.git/info/attributes`. Changes to a `.gitattributes` file that are not
  committed have no effect on the merge.
- A merge that would put a file in place of a submodule's directory stops if
  that directory is not empty. It also stops if a file would replace something
  in another Git repository inside the target, or a directory that is or holds
  one, also if an ignore rule covers it or if it is a bare repository. A bare
  repository whose files the target has committed is replaced like other
  files.

awman asks Git first whether the merge can go ahead. If it would change a file
that you edited or write over an untracked file, it stops, names the files,
and changes nothing. If you marked a file with `--assume-unchanged` or
`--skip-worktree` and edited it, Git's message names only that file. As with
`git merge`, other files that an ignore rule covers can be replaced without a
warning.

When a submodule is removed or becomes a directory with files of its own, what
was in its directory stays there.

After a conflict, the target is as `git merge` leaves it: conflict markers in
the files, and a merge that you can finish with `git commit` or, unless it was
a squash, take back with `git merge --abort`. A few conflicts have no file to
resolve, for example when one side moved the files of a directory to several
others and the other side added a file to it. Git's message then says what to
decide, and the merge is finished in the same way. In a sparse checkout, a
conflict in a file outside its area stops the merge before it changes anything
if there is already a file in that place that differs from the committed one.

If a merge can't be completed for another reason, for example because the disk is
full, because a step takes longer than ten minutes, or because another program
moved or locked the branch meanwhile, awman takes its changes back and the error
gives the reason. Before it changes a file, awman keeps the old files and writes
the new ones to a temporary directory. If that fails, for example because there
is not enough space, nothing is changed. The merge needs space for:

- the new files, on the disk with your temporary files;
- the new files again, on the disk with the work tree, where the old ones stay
  until the merge ends;
- the old files, on the disk with the Git directory, but only if that is another
  one than the disk with the work tree, or if it has no hard links;
- a few megabytes for the merge itself, on the first and the last of these.

If the error says that the files are as they were, that includes ignored files
that the merge had replaced. Otherwise, the error names:

- files that you or a program changed in that moment. They stay as they are.
- files that are missing because they could not be put back, for example because
  there is a new file in place of their directory.
- FIFOs, sockets and devices in an ignored directory that the merge had
  replaced. awman has no copy of them.

It names the first ten of each and counts the others. If one of the old files is
only in awman's directory `awman-merge-*` in the Git directory, awman keeps that
directory, and the error says where it is. Delete it when you have what you need
from it. All other files are taken back. If awman could not take back the index,
the error says that the result of the merge is still there.

When Git can't write a file, it can leave the beginning of it, or an empty file.
awman then removes each file of the merge that has only the beginning of its new
content, and puts the old one back. If you or a program made such a file shorter
in that moment, awman can't tell the difference, and takes that back as well.

If awman itself is killed during a merge, it can't take anything back. It can
leave `index.lock` in the Git directory; awman never removes a lock that it does
not hold, so delete that file before the next merge. The next merge in the same
checkout removes the directory `awman-merge-*` that is left. If that has the only
copy of an ignored file, awman keeps it, and warns at each merge until you delete
it.

Two cases need a step from you before a merge goes ahead:

- A file with a content filter (as Git LFS uses) that was checked out in the
  same second as the last change of the index can count as edited, because awman's
  Git runs no filters to compare it. Run `git status` once in the checkout, then
  merge again.
- A symbolic link that you marked with `--assume-unchanged` or `--skip-worktree`,
  and that a failed merge had changed, is put back with new file data. The next
  merge then reports it as not up to date. Remove the mark, run `git status`, and
  set the mark again.

If the merge failed, awman keeps the worktree and can ask whether to launch a
merge-fix agent. `--on-merge-failure` or `worktree.mergeFix.onFailure` accepts
`ask`, `agent`, or `keep`. The agent works in the merge target, receives the
failed command, output, and unmerged paths, and is asked to resolve and stage
the conflicts without committing. awman then checks for conflict markers and
unmerged paths, stages the affected paths, and completes the merge (including
the required commit for squash mode). A path without conflict markers, such as
a binary file or one that a side deleted, can't be checked this way: if it is
still as the merge target had it, awman completes the merge and warns that the
other side's change is not in the result. After a squash, awman then keeps the
worktree and its branch, because the squash commit does not refer to that
change. awman also warns if a file that the merge target had deleted is in the
result again with the other side's content. A submodule in a conflict is
recorded at the commit that is checked out in it. If `HEAD` changed while the
merge was in progress, awman does not complete it. If the merge had not
started, awman checks the target for uncommitted changes again, as above, and
then tries the merge once more. If verification fails or the agent cannot
start, the worktree is kept. Git paths are handled literally; non-UTF-8 names
require manual resolution and preserve the worktree. A successful merge uses
the normal cleanup path. For a failed squash, awman requires a staged result
and retains the non-conflicting staged changes. An empty result, discarded
index, or agent-authored squash commit cannot establish completion safely, so
awman keeps the worktree for manual review.

When awman commits your changes, before a worktree is created or during the
merge-back, it follows your ignore files, line-ending settings and commit
identity as `git commit` does. It does not look inside submodules or other Git
repositories in the checkout:

- A submodule is recorded at the commit that is checked out in it, also if
  nothing else changed. Uncommitted work inside it is not included.
- If awman can't read that commit, the submodule keeps the one that the
  checkout's index has for it, or in a merge conflict the one of the merge
  target. This is also so for a submodule in a conflict that is not checked
  out; if its directory is missing, it is recorded as removed. Record another
  commit with `git add <path>`. See
  [Submodules and nested repositories](04-security-and-isolation.md#submodules-and-nested-repositories)
  for the layouts that awman reads.
- A repository that the checkout does not know as a submodule is left out.

Each of these is named in a warning.

As with `git add`, some other changes stay out of the commit:

- Files marked with `git update-index --assume-unchanged` or `--skip-worktree`
  keep their committed version, without a warning.
- In a sparse checkout, files outside its area are left out. One warning names
  the first ten and counts the rest. Use `git add --sparse` to stage them
  yourself.

If a commit would contain nothing because everything was left out with a
warning, awman makes no commit and the run continues. A worktree that still
holds changes after its commit is kept after the merge.

The log shows one line for the commit
instead of the Git commands. If another Git command changes the index at the
same moment, awman stops without committing; try again. If
`merge.autoStash` set changes aside for a merge that awman concludes, they are
kept in the stash list and a warning says so; restore them with
`git stash pop`.

For `exec workflow` on the API, headless defaults are `fail` for a dirty merge
target and `keep` after a merge failure; explicitly pass `ask`, `commit`,
`stash`, `agent`, or `keep` as appropriate to select another policy.

These policies govern final merge-back only. Before creating a worktree, the
API's existing headless preparation policy automatically commits a checkout
that is already dirty, even with `--on-dirty-merge-target fail`. Changes made
during the run are subject to the final dirty-target policy. Start with a clean
server checkout if you need to avoid the initial automatic commit.

Every merge-back question has the same keys in the TUI and the CLI,
and Esc (or an empty answer in the CLI) gives the answer that changes the
least:

| Question | Keys | Esc |
|---|---|---|
| What to do with the worktree | `m` merge, `d` discard, `k` keep | keep |
| Merge mode | `m` merge, `s` squash, `l` leave the branch | leave the branch |
| Uncommitted files in the worktree | `y` commit them first, `n` merge without them | merge without them |
| Commit message | the message; an empty answer keeps the suggestion | commit nothing |
| Launch a merge-fix agent | `y` launch, `n` keep the worktree | keep the worktree |
| Clean up the worktree | `y` delete the worktree and branch, `n` keep them | keep them |

In the CLI, Ctrl-C at any question stops the command (exit 130); it never
answers with the default.

Repair uses the last successfully launched step's agent and model, with
`--agent` and `--model` taking precedence. For a parallel group, the last member
launched in source order supplies these defaults; changing UI focus does not
change them.

---

## Workflows in a project

Run `exec workflow` in a tab of a named [project](01-concepts.md#projects) to give every step all of the project's repositories. Every agent step, setup step and teardown step mounts them at `/workspace/repos/<slug>` (setup and teardown containers use these paths too), plus [`/awman/project`](07-configuration.md#editing-setup-with-an-agent) with project-owned setup.

### Selecting workflow inputs

A workflow name is checked in the invoking directory and the selected setup's
workflow locations. If distinct files match, prerequisite review asks which to
use. An absolute path or an explicit `./` path selects one file directly:
`awman exec workflow ./release.toml` always uses the invoking directory's file.

### Selecting a work item

All work-item commands in a named project use the same lookup rules. Settings
inherit from defaults, then global, then the primary repository, then project
overrides. Relative `workItems.dir` and `workItems.template` paths start at the
primary root. The default directory is `aspec/work-items`. See
[work-item configuration](07-configuration.md#precedence-in-a-named-project).

An unqualified number searches the effective project source and the bound
repositories. Siblings use their own work-item settings. The same file or issue
found through multiple sources appears once, with all its source labels.

```sh
# Search for number 42; prerequisite review asks if several items match
awman exec workflow implement.toml --work-item 42

# Select local item 42 in the web repository
awman exec workflow implement.toml --work-item repo:web:local:42

# Select the effective project source, in either setup mode
awman exec workflow implement.toml --work-item project:42
```

`local:42` searches local directories; `#42` and `github:42` search GitHub issue
repositories. `repo:<slug>:<ref>` limits lookup to a bound repository, while
`project:<ref>` uses the effective project settings. An exact reference such as
`example/web#42`, `linear:ENG-42`, or `http:team:ABC-42` selects that item.
A scoped exact reference must belong to that source's configured provider or
GitHub repository. Scoped paths start at the named repository root; unscoped
relative paths start at the invoking directory. Scopes are case-insensitive.

Before a workflow allocates a worktree or starts an agent, prerequisite review
lists an ambiguous work item alongside Git identity, SSH, token and image requirements.
Press Enter in the summary to resolve unmet prerequisites: choose the work item,
then continue through the credential questions in the same flow. The choice shows candidate titles, sources and exact
`--work-item` references in separate, scrollable entries. Number keys select an item;
page controls and Cancel remain visible below the list. Long lists have more pages. If some sources could not
be checked, it shows those failures and asks before using a verified match.
A provider's “not found” may also mean “no access”, so it cannot silently make
another match the winner. Esc or Ctrl-C cancels without starting the run.

If HTTP providers share the same URL prefix, review asks which provider to use.
An explicit `http:<name>:<URL>` selects a provider; the URL must be inside that
provider's configured base URL.

Headless, JSON, API and `--check-prerequisites` runs require an exact choice.
Ambiguous items fail with `work_item_ambiguous` (exit 2); ambiguous workflow
files fail with `workflow_file_ambiguous` (exit 2). Missing items report the
sources checked (`work_item_not_found`, exit 4). Incomplete lookups report the
failed sources and available choices (`work_item_lookup_failed`, exit 1).
Other work-item commands also print exact references when a choice is needed.

The selected item's content is fixed for the run. Separate files sharing a
number keep separate worktrees and saved state. Candidate displays omit item
bodies and URL credentials, queries and fragments.

### Choosing a repository for a step

Steps run in the primary repository unless they name another with `repo`.
Every step, setup entry and teardown entry can also set `repos` to limit which
bound repositories that entry can access. `repos` is an array of project
repository slugs; when omitted, all bound repositories are mounted, preserving
the usual behavior. The repository selected by `repo` must also be listed in
`repos`; if `repo` is omitted, the primary repository must be listed because it
is the working directory. For example:

```toml
[[setup]]
type = "run_shell"
command = "npm ci"
repo = "web"
repos = ["web", "api"]

[[step]]
name = "api"
prompt = "Add the new endpoint in this repository."
repos = ["api"]

[[step]]
name = "client"
repo = "web"
repos = ["web", "api"]
depends_on = ["api"]
prompt = "Update the client to call the new endpoint in /workspace/repos/api."

[[teardown]]
type = "commit_changes"
repo = "web"
repos = ["web"]
message = "Update client"
```

YAML uses the same fields on each entry:

```yaml
steps:
  - name: client
    repo: web
    repos: [web, api]
    prompt: Update the client to call the endpoint in /workspace/repos/api.
```

`repo` sets the working directory and the repository a Git action targets;
`repos` controls visibility. A narrowed entry sees only its selected
repositories under `/workspace/repos/`, in its project prompt, and under
`/awman/context/repos/`. `read_only_workspace` and `--plan` make the selected
repositories read-only. The dynamic leader still sees every repository, while
the steps it generates may set `repos`.

Invalid selections stop before prerequisite review, worktrees or containers.
The error names the step or phase entry. In these examples, `step 'client':`
is the location prefix; setup and teardown errors use `setup step <i>:` and
`teardown step <i>:` instead.

- `` step 'client': `repos` is only valid in a named project; this session has no bound repositories ``
- `` step 'client': `repo = "web"` is only valid in a named project; this session has no bound repositories ``
- `` step 'client': `repos` must name at least one project repository; omit it to mount all ``
- `` step 'client': `repos` lists repository `api` more than once `` (duplicates are case-insensitive)
- `` step 'client': unknown project repository `cli` in `repos` (bound: api, web) ``
- `` step 'client': unknown project repository `cli` (bound: api, web) `` when `repo` names an unbound slug
- `` step 'client': `repo = "web"` is not in `repos` (api); the working-directory repository must be mounted ``
- `` step 'client': `repos` (web) omits the primary repository `api`, which is the working directory when `repo` is absent; add `repo` or include it ``
- `` step 'client': `repos` needs `repo` because no primary repository is known `` when awman cannot determine a primary working directory
- `` setup step 0: Git fetch/CI steps cannot select secondary repository `web`; workflow credential grants cover only the primary repository `` for secondary setup `pull_branch` or `poll_ci`
- `` teardown step 0: publishing steps cannot select secondary repository `web`; workflow credential grants cover only the primary repository `` for secondary teardown `poll_ci`

An overlay that exposes a repository omitted from an entry is refused too:
```text
workflow: step 'client': overlay /home/me/code/api exposes project repository `api`, which this entry does not mount
```
This applies to overlays from the workflow, the step, your configuration and
`--overlay`, and relative paths are resolved from the session's working
directory. The check runs before prerequisites, images or worktrees.

Two repositories with the same `origin` (or the same directory name and no
remote) share one repository context store. An entry that requests
`context(repo)` and omits one of them is refused before prerequisites, because
the other's mount would expose the omitted repository's knowledge:

```text
workflow: step 's': context(repo): repositories `api` and `docs` share one repository context store (same origin or directory name), and this entry omits `docs`; mount both with `repos`, or give the repositories distinct origins
```

Each entry's `repo` selects the checkout affected by its repository-specific
actions. For example, `commit_changes` commits only in that repository;
`run_shell` and `run_script` execute in that entry's selected working
directory; `checkout_create_branch` and `clone_repo` use that checkout.
`push_branch` and `create_pull_request` publish the selected repository only
when a secondary has its own publication block and consent. `commit_changes`
may target a secondary. `pull_branch`, setup `poll_ci` and teardown `poll_ci`
remain primary-only; selecting a secondary for one is refused during preflight.
Omitting `repo` selects the primary.

Automatic final merge, push, pull-request creation and CI repair/polling apply
to the **primary repository only**. A teardown entry that requests `push_branch`
or `create_pull_request` for a secondary must specify its `repo` and a
`[teardown.publication]` block. Without it, validation reports, for example:

```text
teardown step 0: push_branch for secondary repository `web` needs a [teardown.publication] block; `repo` alone never publishes
```

The publication block and this run's consent are also required for the actual secondary
publication; see [Explicitly publishing a secondary repository](#explicitly-publishing-a-secondary-repository).

### Explicitly publishing a secondary repository

A named-project teardown can request a push or pull request for a secondary
repository by setting `repo` and adding a `publication` block to that
publishing step. For example:

```toml
[[teardown]]
type = "push_branch"
repo = "web"
abort_on_failure = true
[teardown.publication]
remote = "https://github.com/example/web.git"
token_env = "WEB_PUBLISH_TOKEN"
```

Use the same `repo` and `[teardown.publication]` fields on a
`create_pull_request` teardown step to request a secondary pull request.

The workflow entry is a request, not permission to use credentials. In an
owner's interactive run, awman asks for consent for the named repository,
destination host and remote, operation and token environment variable.
Choose **Authorize this operation for this run** to grant it or **Leave this
repository unpublished** to deny it. Resuming asks again. Headless and non-owner runs do not grant secondary
publication, and every publishing step needs its own `[teardown.publication]`
block and this run's consent: a `repo` selector alone never publishes.

`token_env` must name a variable you set aside for publication, ending in
`_PUBLISH_TOKEN` (for example `WEB_PUBLISH_TOKEN`). awman refuses any other
name, so a workflow cannot send an unrelated secret such as an API key to a
Git host. A publication block on the primary repository, or one whose
`token_env` does not end in `_PUBLISH_TOKEN`, is refused when the workflow is
validated, before any worktree is created. A dynamic workflow written by a leader agent cannot request
secondary publication at all; publish its retained checkout yourself. A secondary
publication does not inherit the primary repository's token or host `gh`
login, and the configured token must be available for the granted operation.
Secondary publication currently supports HTTPS with `token_env`; SSH and
credential-acquire commands are refused. If a publish is denied or fails,
the workflow reports the retained checkout path so you can review and publish
it yourself. Each repository's publication outcome is its own: a declined or
failed secondary publication is reported for that repository with a warning,
and does not fail the run or stop the primary's automatic merge or publishing.
If a branch was pushed and a later step for the same repository fails, the
summary still says the branch was published, and work added to a checkout after
its publication (new commits or uncommitted changes) is reported as such. awman's own
check before a publication does not look inside a submodule and warns that it
did not check there. The publication step in the container still uses plain
`git status`, so uncommitted edits inside a submodule can stop it there.

Secondary publication is never added to automatic publishing: primary push,
pull-request and CI repair behavior cannot publish a secondary repository on
its own. The remote, binding and branch are checked when the requested action
runs, and the remote must still be the URL the repository had before the
first agent ran: if an agent changes it, the repository stays unpublished.
A pull request is reused only while it is open; if the branch's earlier pull
request was merged or closed, awman opens a new one. A pull request is reported
only when the remote branch is at the checkout's current commit: push the
branch first (for example with a `push_branch` step for the same repository),
otherwise the step fails with `secondary_publication_unpushed_head`.

### Checks before the first step

awman checks every `repo` and `repos` value, every [`context()` overlay](08-overlays.md#contextproject-and-repository-context-in-a-project) and every agent against the project before it starts. All the agents must [work in a project](03-agent-sessions.md#which-agents-work-in-a-project). `--plan` and `read_only_workspace = true` make the repositories mounted for that entry read-only.

[Dynamic workflows](06-dynamic-workflows.md) work too. The leader starts in the primary repository and sees all repositories; generated steps may set `repo` and `repos`. Because dynamic mode uses a worktree, every project repository must be a Git repository.

### Project worktrees

With `--worktree` (or the worktree implied by `--yolo`, `--auto` or `--dynamic`), **every** repository gets its own worktree, mounted at the usual slug path:

- A writable run is refused, before anything is created, if the project includes a plain directory.
- Before creating worktrees, awman checks every bound repository, including the primary. For each repository with tracked or untracked changes, choose **Commit first**, **Use last commit**, or **Abort**. Each prompt names the repository. Use last commit leaves its changes in the source checkout; abort stops before worktree creation. Existing resumed worktrees keep their own contents.
- The primary repository's worktree behaves as described under [Worktrees](#worktrees), including the questions and [merge-back](#worktree-merge-back).
- Every repository is suggested the same branch and worktree folder name, and the project's name is not part of it. Two projects that share a repository, or two runs with the same suggestion, never share a worktree: a name already taken gets the next free numeric suffix in **every** repository, so the names stay in step. You can review and edit the name for each repository in the single [names editor](#branch-and-worktree-names). Automatic cleanup never deletes a branch that already existed before the run, even when its unused worktree is removed.
- Every bound repository gets its own worktree for the run, even when a step's `repos` list omits that repository. Each worktree starts from that repository's last commit, so uncommitted files in the original checkout are not copied into it. Repository-specific teardown actions operate on the selected repository's worktree; ordinary automatic final merge and publication still apply only to the primary. Awman removes an unused, unchanged secondary worktree, and keeps one that has changes, commits, a checked-out submodule or nested repository, or a safety reason that prevents removal. A kept checkout is reported for manual review with its repository, path, branch and whether it has uncommitted changes or new commits; the final status also calls out retained secondary checkouts. Use the [explicit secondary publication](#explicitly-publishing-a-secondary-repository) request when the workflow should push or open a pull request for one. A published checkout is also retained and its location is reported.
- Resuming reuses the worktrees, provided each is still on the run's branch; a worktree switched to another branch stops the resume (`project_worktree_branch_mismatch`). A fresh run never takes over a name that is in use: awman suggests a free one instead, and an existing branch is never reused, reset or overwritten. To continue earlier work, resume that run.
- Only one invocation at a time can use a run's worktrees. A second `exec workflow` for the same run while the first is still running stops before preparing anything (`workflow_run_in_progress`). The claim ends with the process, so a crashed run never blocks a later resume.
- Recreating (`--on-existing-worktree recreate` or the Recreate answer) discards the run's existing worktrees and branches in **every bound repository**, including their uncommitted changes and branch commits, then starts fresh from each source repository's `HEAD`. awman checks all existing worktrees before deleting any; a locked worktree, one that no longer belongs to its repository, or one that has switched branches blocks the operation (`project_worktree_recreate_blocked`). Missing secondary worktrees are created normally. Explicit `--on-existing-worktree recreate` also handles remaining secondary worktrees when the primary was already removed.
- If a merge fails, no merge-fix agent runs in a project, even if you or `--on-merge-failure agent` ask for one; awman says so and keeps the worktree for you to resolve.

Cancellation never publishes any repository. Awman lists the checkouts it kept
(including when it finishes an interrupted cancellation later) so you can
inspect them manually. A worktree that was removed while its branch had to be
kept is reported with that branch.

### State and resuming

Workflow state of a project run is saved privately in awman's data home, under the project, never in a bound repository. A paused run is offered for resume only while the project's settings and repositories are unchanged; after a change awman says the paused run was not resumed and starts from the beginning.

Resuming also requires the original worktrees. If a worktree was removed and preparation recreates it, awman refuses to resume the saved progress. Review the current prerequisites and start a fresh workflow run instead.

While it runs, a project workflow keeps:

- **Its images.** If an image is rebuilt mid-run (for example from another tab), the next step stops with "changed while this invocation was running"; rerun the workflow to use the new image.
- **Its repository contexts.** Every step mounts the same `/awman/context/repos/<slug>` stores chosen at the start, even if a repository's `origin` changes during the run.
- **The project.** The project cannot be deleted while the workflow runs, and with a writable project folder its settings cannot be changed through awman either.

---

## Attaching to a running workflow

A workflow another process is running — one started through the API or the daemon's queue, or a squad task's run — can be watched, and stepped into, from an ordinary TUI command tab with `attach`:

```
attach cmd_01J...                 # a command the daemon is running
attach cmd_01J... --step implement
attach cmd_01J... --read-only
attach task_01J...                # a squad task's run (or: squad attach issue-triage)
```

Use the full ID. In the TUI an attach without a terminal selector **follows the whole run**: the leader or first step, then every later step and parallel container as it starts, with the [Workflow Overview](#workflow-overview-and-step-status) and status log alongside. When the run ends, the viewer ends. `--step` limits the viewer to terminals for the named step, and `--read-only` watches without requesting input or resizing the agent's terminal (see [Agent sessions: Attaching](03-agent-sessions.md#monitoring-running-agents)).

A few rules apply to every attach:

- **It is pinned to one run.** The viewer follows the run it first found. It never moves to a later run of the same task or command, and a response from a replaced run is never shown.
- **Read-only means read-only.** With `--read-only` you can watch the terminals and the workflow overview without typing into an agent, resizing it, requesting input control or changing the workflow.
- **Live workflow controls.** Attaching to a whole Squad run opens a separate view of its existing task tab, including any current countdown and Workflow Control Board. Authorized viewers can use the board and countdown controls, including **a** to explicitly abort. Read-only views display pending decisions with control actions unavailable. Attachment to command IDs and attachment filtered by step or container currently show the run's terminal output and available workflow overview only.
- **Detaching keeps the run going.** **Ctrl+C** and **Ctrl+\\** end your attachment, including while a countdown or the control board is open. Closing the attachment view returns to the original tab. To abort the run, use the authorized workflow controls. See [Detaching from a container](02-using-the-tui.md#detaching-from-a-container).
- **A command running inside another local awman process can't be attached to.** Its terminals aren't served by the daemon, so `attach` reports that the owner is unreachable. A finished daemon command can still be opened, one terminal at a time, to read its history.

### Squad task tabs

Squad's task tabs are the same thing without the typing: when a [squad](12-squad.md) task starts its leader after image preparation, the daemon opens a workflow tab for it, and every TUI selecting Squad shows it. The tab behaves like an `exec workflow` tab — Workflow Overview, status log, yolo countdown, the Workflow Control Board (**Ctrl+W**), dialogs, **Ctrl+M**/**Ctrl+O**/**Ctrl+S** window cycling, scrolling and copying — but it takes no commands, it opens in the background, and it closes by itself 30 seconds after the run ends. Squad runs never wait for you: every answer was captured when the task was created, and anything a run would otherwise ask fails it immediately. Closing a running task's tab (**Ctrl+C**, then **Ctrl+T** in the close-tab dialog) stops the run for every TUI; detaching does not apply, because the tab is the run's own view. See [Squad in the TUI](12-squad.md#squad-in-the-tui).

---

## Workflow control board (TUI only)

Press **Ctrl+W** at any time to open the **workflow control board** — a popup that lets you redirect execution without waiting for the current step to finish. Ctrl+W works regardless of whether the container window is maximized or minimized.

At final review, **Esc** hides the board so you can read the agents' output.
Live agents keep running, and **Ctrl+W** reopens the board whether they are
still running or have exited. This works with both builtin and daemon
backends; choose **Finish** when you are ready to proceed to teardown.

There are two variants of the control board:

### Lightweight step confirmation (between steps)

When a step completes and the next step is ready, awman shows a compact confirmation dialog:

```
╭─ Step 'implement' done. Advance to 'test'? ─╮
│                                             │
│  [Enter] yes  [Esc] pause  [Ctrl+W] details │
╰─────────────────────────────────────────────╯
```

| Key | Action |
|-----|--------|
| **Enter** | Advance to the next step |
| **Esc** | Pause and wait for your input |
| **Ctrl+W** | Open the full workflow control board for more options |

### Full workflow control board (between or during steps)

The full control board appears when you have multiple options or want fine-grained control. It can be opened mid-step without disrupting the running container:

Agent reports appear as status information while the step runs. Reports of
`working`, `idle`, `done`, `blocked`, or `error` do not by themselves mean the
step has failed. The red failure board describes a step that has exited and
been recorded as failed. This applies to both builtin and daemon backends.

With either backend, an untouched board opened by an agent report closes
automatically when the agent resumes. Typing or scrolling on that board keeps
it open. A board closed by the engine or another attached frontend cannot use
a late answer to advance the next step's dialog.
The container title and minimized bar show the agent's reported state beside
the step name and take their colour from it; countdowns and container
statistics give way when the window is narrow. Each step's window names the
agent and runtime that step was launched with (see
[Window titles and colours](02-using-the-tui.md#window-titles-and-colours)).

```
╭───── Workflow Control ──────╮
│ Step: implement             │
│                             │
│    ↑ Restart current step   │
│                             │
│ ← Prev   → Next (new cont.) │
│                             │
│    ↓ Next (same container)  │
│                             │
│ [Arrow] select  [Esc] done  │
╰─────────────────────────────╯
```

#### Between-step actions

| Key | Effect | Container killed? |
|-----|--------|-------------------|
| **↑** | Restart current step — reset to Pending and relaunch in a fresh container | ✓ Yes |
| **←** | Cancel to previous step — mark current step Pending and re-run the most recently completed step | ✓ Yes |
| **→** | Next step: new container — mark current step Done and advance in a new container | ✓ Yes |
| **↓** | Next step: same container — mark current step Done and send the next step's prompt to the existing container via PTY | ✗ No |
| **Esc** | Dismiss and continue waiting | ✗ No |

#### Mid-step actions (when step is running)

When you open the control board **while a step is actively running**, the same actions are available, but with different implications:

| Key | Effect | Container killed? | Step status |
|-----|--------|-------------------|-------------|
| **→** | Force advance — mark current step Done regardless of completion and launch the next step | ✓ Yes | Treated as succeeded |
| **↓** | Continue in current container — queue a message for the running agent to process | ✗ No | Continues running |
| **Esc** | Dismiss — let the step continue running undisturbed | ✗ No | Continues running |
| **↑**, **←** | (same as between-step) | ✓ Yes | (same as between-step) |

The dialog title shows `Workflow Control (step running)` when opened mid-step. Actions that kill the container display a sub-note in gray: `↳ kills running container`. The dismiss action shows: `↳ step keeps running`.

### Next step: same container

The **↓** action reuses the already-running container — the next step's prompt is written directly to its PTY stdin. Useful when the container has already installed dependencies or built artifacts that the next step needs. If the PTY session has closed, awman falls back to a new container and shows a status message.

If the next step requires a **different agent** than the current step, the **↓** option is unavailable. In the TUI it renders greyed out with the message:

```
Next step uses agent 'codex'; cannot reuse current 'claude' container.
```

In command mode, the "same container" prompt is skipped entirely and the explanation is printed instead. Use **→** (new container) to advance, which always works regardless of agent.

### Manual vs. automatic opening

Ctrl+W works at any time when a workflow is active in the current tab — there are no other preconditions. It works mid-step, between steps, during a yolo countdown, or while another dialog is open (the existing dialog is dismissed first). It also reopens the end-of-workflow board after you dismiss it to review the last agent's output, for static and `--dynamic` workflows alike, and whether the tab runs the workflow itself or on the awman daemon.

### When a step fails

If an agent step's container exits unexpectedly, awman does **not** end the workflow. It opens the control board with the failure attached, so you can recover in place:

```
╭───────── Workflow Control — step failed ─────────╮
│ Failed step: implement                           │
│   Exit code: 1                                   │
│   Ran for 214s                                   │
│                                                  │
│    ↑ Restart failed step                         │
│                                                  │
│ ← Cancel to previous step   → Skip to 'review'   │
│                                                  │
│    ↓ Next: same container                        │
│      the failed step's container has stopped     │
│                                                  │
│ [^C] Cancel workflow   [Esc] Pause               │
╰──────────────────────────────────────────────────╯
```

| Key | Effect |
|-----|--------|
| **↑** | Restart the failed step in a fresh container |
| **←** | Go back to the previous step and re-run it — both it and the failed step return to pending, so the failed step runs again once its predecessor succeeds |
| **→** | Skip the failed step and start the next one in a new container |
| **Esc** | Pause the workflow — the state file is kept, so a later run can resume from here |
| **Ctrl+C** | Cancel the workflow |

There is no "Enter to finish workflow" on a failure board — finishing a run on a failed step is never what you want, so **Ctrl+C** is the deliberate way out. The container's recent output is also saved to a log file; see [Container failure logs](#container-failure-logs).

The same recovery applies when the builtin runtime loses an execution stream
before receiving the agent's exit status, including in the TUI with the daemon
backend. The board shows **Exit status unavailable** and the stream failure
reason. This can happen when the guest execution channel closes, the guest
reports an execution failure, or the output receiver falls behind and loses
events. Press **↑** to retry the step in a fresh container using the existing
workflow worktree. Awman confirms that the old execution has stopped before
offering recovery; if stopping it fails, the error ends the run. Steps configured
with `abort_on_failure` keep their abort behavior.

An arrow the board does not offer does nothing. On the *first* step there is no previous step to go back to, and on the *last* one there is nothing to skip ahead to; those arrows are shown greyed out with the reason, and pressing them leaves the board where it is.

In command mode the same choices are printed as a menu on stderr (`[r]` restart, `[b]` back, `[n]` next, `[p]` pause, `[a]` abort), and only the ones that apply are listed.

If several steps of a [parallel group](#parallel-workflows) fail, the board opens once per failed step, in the order the containers exited. Each failure is a separate decision — recovering one does not quietly decide the others.

### Failed steps without a user (squad, API, `--headless`)

An unattended run has nobody to ask, so the engine handles a failed step itself:

1. It starts a 60-second countdown, reported through the same channel as a stuck-step countdown — but labelled as a retry, so a run that is recovering is never mistaken for one that is advancing.
2. When the countdown expires, it retries the failed step **once**.
3. If the same step fails again, the whole workflow fails with that step's exit code.

A step marked `abort_on_failure = true` still stops the workflow immediately, with no countdown and no retry. The retry allowance is per step, and separate from the one a step gets for a credential refresh — a step can use both.

---

## Workflow Overview and step status

The TUI's Workflow Overview shows each step, its agent or model override, and whether it is pending, running, complete, failed, or being repaired. Setup and teardown have their own columns. Press **Ctrl+O** to expand parallel groups; **Ctrl+W** opens the full control board. See [Using the TUI](02-using-the-tui.md#the-workflow-overview--ctrl-o) for layout and scrolling.

| Mark | Meaning |
|---|---|
| `●` | Running (blue) or pending (gray) |
| `✓` | Completed |
| `✗` | Failed |
| `🔧` | Repair agent running |
| `⚠️` | Stuck; see below |

### Stuck steps

If an agent without program status produces no output for the configured timeout (30 seconds by default), awman marks it stuck. New output clears the state. In yolo mode, a 60-second countdown then advances the step. Without yolo, the control board opens so you can choose what to do when you attend the run; an unattended run (`--headless`, stdin that is not a terminal, or the API) only warns and lets the step run until its agent exits. An agent reporting `working` is not marked stuck for silence. See [Auto-advance when stuck](#auto-advance-when-stuck-yolo-mode).

---

## Agent-reported status

Agents that report status can say `working`, `done`, `idle`, `blocked`, or `error`. A `working` report keeps the step running even when output is quiet. In unattended or yolo runs, `done` and `idle` start a 10-second countdown to advance an intermediate step. In an interactive run, awman waits for you to review the final agent step before teardown, including when the agent exits on its own. Open the control board with **Ctrl+W** to finish or change course.

`blocked` and `error` do not skip a step. An attended run opens the control board or leaves the agent available for repair. In an unattended run, `blocked` fails after a 60-second countdown if it stays unresolved. A step that exits while still reporting `blocked` or `error` fails even with exit code 0. Each agent in a parallel group has its own status.

If an agent stays at `working` but hangs, silence detection cannot tell that it is stuck; the TUI may show `working · silent …` as a hint. Agents without status reports use the silence rule below.

## Auto-advance when stuck (yolo mode)

When a running workflow step whose agent is **not reporting program status**
produces no output for the configured stuck timeout (30 seconds by default),
the engine marks that step stuck. What happens next depends on the permission mode:

- **In [yolo mode](03-agent-sessions.md#--yolo):** a **60-second countdown** starts, and the workflow auto-advances when it expires.
- **In every other mode, when you attend the run:** the [workflow control board](#workflow-control-board-tui-only) opens automatically so you can decide what to do.
- **In every other mode, when nobody attends the run** (`--headless`, stdin that is not a terminal, or the API): awman prints a warning and keeps waiting. Once the agent has produced its first output, silence alone never stops the step or changes its status: it runs until its agent exits, and that exit code decides the result. A long, quiet build or test run is therefore safe, but an agent that never reports and truly hangs waits until the run is cancelled. Use `--yolo` if a silent step should be advanced for you.

Stuck detection is unified across all frontends (TUI, CLI, and API) and tracks output activity on stdout and stderr. For a non-reporting agent, any new output — even a single byte — immediately clears the stuck state. Reports take precedence: `working` suppresses silence detection, while a `done`, `blocked`, or `error` report is handled as described above. Each container is tracked independently, so one noisy agent never masks detection on its siblings.

**Active-tab suppression:** if you are actively pressing keys or scrolling on the currently active tab, the stuck timer is held back even while the container is silent — the timer starts only once both the container and you have been idle for 30 seconds. Background tabs are always judged on output time alone.

### How the countdown appears

**TUI — Active tab (yolo countdown dialog):**

When the stuck tab is currently active in the TUI, the countdown dialog opens:

```
╭─────── Yolo: Auto-Advance ──────────────╮
│ Step: implement                          │
│                                          │
│  No activity detected.                   │
│  Advancing to next step in  47s...       │
│                                          │
│                    [Esc] cancel          │
╰──────────────────────────────────────────╯
```

The dialog updates every ~100 ms to show the remaining time.

**TUI — Background tab (tab bar countdown):**

When the stuck tab is in the background, no dialog opens. Instead, the tab bar shows a live countdown: the tab alternates between yellow and purple every second, with the label cycling between `⚠️ yolo in N` and `🤘 yolo in N` (where `N` is the remaining seconds):

```
┌─ Tab 1: myproject ─────────┬─ Tab 2 ⚠️  yolo in 38 ─────┐
│  chat                        │                              │
└──────────────────────────────┴──────────────────────────────┘
```

This lets you monitor all tabs' countdown state without leaving your current work.

**CLI and API:** countdown status messages go to the message sink (stderr for the CLI, the event stream for the API) and are **throttled to one every 10 seconds**, even though the countdown updates internally every ~100 ms. The TUI receives every tick and renders the countdown at full granularity.

### Interacting with a countdown

- **Switching to a tab that is counting down** opens the yolo dialog immediately at the remaining time — the timer is never restarted from 60 seconds.
- **Switching away** with **Ctrl+A** / **Ctrl+D** while the dialog is open closes the dialog and lets the countdown continue in the background. You are never forced to resolve it first.
- **The dialog is modal**: while it is up, the agent beneath it receives no keystrokes. Other keys are ignored and leave the dialog open.
- **Esc** cancels the countdown of the agent on screen and closes the dialog; other agents' countdowns keep running. A countdown started by the agent's `done` report stays cancelled for that transition: a repeat of the same report, or the agent settling from `done` to `idle`, does not restart it, and the next `done` after the agent has worked again starts a fresh countdown, even when its text is identical. If a silent container goes silent again, a fresh 60-second countdown begins — there is no backoff.
- **Ctrl+W** cancels the on-screen agent's countdown the same way and opens the Workflow Control Board for that agent. Choosing an action there, or closing the board with Esc, leaves the countdown cancelled.
- **Ctrl+S** switches to the next parallel agent whether or not the dialog is up. The dialog then shows the newly focused agent's own countdown, if it has one.
- **Output resuming mid-countdown** clears the stuck state, cancels the countdown, and returns the tab to its normal colour.

**Reports never start a countdown before the agent has worked.** An agent that reports `idle` or `done` while it is still starting up does not arm a countdown or advance the step; awman waits until it has seen the agent actually work in that execution. There is no startup delay to wait out. An agent that reports `idle` or `done` at startup and never starts working is treated like a silent agent: once the stuck timeout passes without output, the usual silence countdown (or stuck notice) applies, so an unattended `--yolo` run never waits forever. In an interactive final parallel group, a member that has only reported `idle` or `done` at startup is not yet ready for review. Each new execution (a retried step, a replacement agent or an `on_failure` attempt) starts fresh, so a previous run's dismissal or working state never carries over. Blocked and error reports are never held back.

**When the countdown expires:**

- In an earlier stage, awman kills the stuck step's container and advances to the next ready step.
- In an interactive final parallel group, each expired countdown leaves its agent running. Once every member is ready for review, the Workflow Control Board opens; finishing there stops the agents before teardown.
- The last remaining sequential step in an interactive run opens the Workflow Control Board when its agent becomes idle or exits; it stays alive for review if it has not exited.
- In the TUI, the killed container's window closes immediately, leaving the [summary bar](02-using-the-tui.md#when-the-container-exits) behind — the window only closes on actual container death, never while the container is merely stuck or while the countdown is still running

In the background this happens without you switching to the tab; the tab returns to its normal colour and label as soon as it moves on to the next step.

---

## Container failure logs

While a workflow runs, awman keeps a rolling buffer of the **last ~100 lines** of combined stdout/stderr for each step's container. If a step container exits with a **non-zero exit code that awman did not cause**, awman writes that buffer to a log file and prints an error telling you where it went:

```
Step 'build' container 'awman-quick-brown-fox' exited with code 1. Recent output saved to /home/you/.awman/logs/9f8c…-build-awman-quick-brown-fox.log
```

The log path follows the pattern:

```
~/.awman/logs/{workflow-id}-{step-name}-{container-name}.log
```

- `{workflow-id}` is the workflow's invocation id (a UUID), so re-runs never overwrite each other.
- `{step-name}` and `{container-name}` identify exactly which step and container failed — useful when several steps run in parallel.

This gives you the container's final output for debugging even after the TUI has scrolled it away or the container has been removed.

**When a log is *not* written:** awman only writes a failure log when the container failed on its own. Containers that awman itself stops — yolo auto-advance, control-board **Abort**/**Pause**/**Finish**, a stuck-step cancel, `abort_on_failure` killing sibling steps, or a startup-grace kill — exit as *expected*, so no log is written for them.

**Setup and teardown output.** The output of setup and teardown phases is captured in full to a private temporary file on disk (bounded memory) so a failing phase can be diagnosed. Quiet commands are not killed for silence at startup, though Ctrl-C and overall deadlines still apply. If capturing stops (disk error, or a 256 MiB per-step cap), awman keeps the last 100 lines, prefixes the transcript with `[awman: transcript incomplete after <n> bytes: <reason>; the last 100 lines follow]`, shows a warning, and leaves the step's real exit status unchanged. If the private spool directory is not owner-only, the step is refused before it starts. The failure log described above can still hold only the recent output of very large transcripts.

The `~/.awman/logs/` directory is created on demand and is never cleaned automatically; delete old logs whenever you like.

---

## Workflow state persistence

awman saves workflow state to:

```
$GITROOT/.awman/workflows/<repo-hash8>-<work-item>-<workflow-name>.json
```

The file records the status of every step, the container ID used for each step, and a SHA-256 hash of the workflow file.

### Resuming

If a saved state file exists when you run `exec workflow`, awman offers to resume from a named step:

```
╭──── Resume previous workflow? ─────────────────────────────╮
│ A previous run of 'implement-feature' left resumable state │
│ on disk.                                                   │
│                                                            │
│ Workflow: implement-feature                                │
│ Work item: 0027                                            │
│ Progress: 2/5 step(s) completed.                           │
│                                                            │
│ Resume it from one of these steps, or start over?          │
│                                                            │
│  [1] Resume from 'implement' (the step that failed)        │
│  [2] Resume from 'design' (the step before it)             │
│  [3] Resume from 'review' (the step after it)              │
│  [f] Discard the saved state and start over                │
│  [q] Cancel — leave the saved run alone and do nothing     │
│                                                            │
│  [Esc] Cancel — leave the saved run alone and do nothing   │
╰────────────────────────────────────────────────────────────╯
```

This is the same prompt, with the same three start points, that [`--dynamic`](06-dynamic-workflows.md#resuming-a-failed-dynamic-run) shows — the two modes resume identically. Picking a step reruns that step and every step that depends on it, directly or indirectly. Completed or skipped steps on other branches keep their status in the overview and do not run again. Unfinished prerequisites of the selected step are marked skipped so you can resume past them; unfinished work on other branches remains eligible to run.

The first start point is named after what actually stopped the run: *the step that failed*, *the step that was cancelled*, or *the step the run stopped on* when the run was interrupted rather than failed.

**`f` is the only way to discard the saved run**, and it is not undoable — the state file goes, and in `--dynamic` mode the generated workflow goes with it. **Esc (or `q`) cancels the command instead**: nothing runs, nothing is created, nothing is deleted, and the same prompt is waiting the next time you run it. In command mode a blank line or the end of input cancels too, a typo is asked again, and Ctrl-C stops the command (exit 130); none of them discards.

The question is asked before the worktree is prepared, so cancelling really does leave the disk untouched.

**Resuming after names or settings change.** A saved run remembers the branch and worktree it was given. Resuming, recreating and cleaning up use those recorded names, not new ones built from the work item's current title, the project's name or your `worktree.naming.*` settings, so editing an issue title or changing the prefix between attempts never orphans the run. Names a run already has are shown as existing and cannot be edited. Work created by an earlier version is not found automatically: a saved project run that did not record its branch stops with guidance to open that work with `--branch` or `--worktree`.

When the previous run completed every step there is nothing to resume, so awman says so and starts fresh rather than offering a choice with one sane answer.

[`awman clean`](13-cleaning-up.md) removes the saved state and [workflow context directory](08-overlays.md#contextproject-and-repository-context-in-a-project) of finished runs. Failed, cancelled and interrupted runs keep both, so they stay resumable. Run it from a repository to include that repository's saved state.

Runs with nobody at the keyboard (`--headless`, the API server) resume at the step the previous run stopped on, preserving the work already done. A squad task is the exception: each scheduled evaluation is its own run, so it always starts over. None of them can cancel — there is nobody to press Esc.

### Resuming after a full disk

If awman cannot save the workflow state because the disk is full, the run fails
with a "no space left on device" message and its running step containers are
stopped. Free space, then run the same `exec workflow` command and resume.
Resume starts from the last state that was saved, so a step that finished but
could not be recorded runs again. See
[When the disk is full](16-daemon.md#when-the-disk-is-full) for what else is
affected.

If the disk filled up during teardown, every step had already completed, so the
same command starts fresh and runs all steps again. To keep the finished work,
don't rerun it: finish the teardown (commit, push or pull request) by hand in
the run's worktree.

### Workflow file changed

If the workflow file has changed since the state was saved, awman asks before resuming: `awman: workflow file changed since last run; resume anyway? [y/n]` in the CLI, or a **Resume workflow?** dialog in the TUI. Answering no stops the command and leaves the saved state alone. A `--headless` CLI run answers no, and the API answers yes.

If you resume, steps the saved run has but the file no longer defines are dropped (see [Unfinished steps](#unfinished-steps)).

### Unfinished steps

Two kinds of step are terminal in the saved state but not actually *done*, and awman resets both to pending when it loads that state, naming them as it goes:

```
awman: Interrupted steps detected (prior crash?): implement. Resetting to Pending.
awman: Previous run left these steps unfinished: review, ship. Resetting to Pending.
```

The first line covers a step that was still running when awman exited — a crash or a kill. The second covers steps a previous run left `Failed` or `Cancelled`, which is what a failed step and an aborted workflow leave behind.

This reset matters more than it looks: an aborted run marks *every* remaining step cancelled, so without it the saved state would read as "all steps terminal" — indistinguishable from a finished run — and resuming would report success without executing anything. Steps that genuinely succeeded or were skipped are never touched, so a resume still picks up exactly where the previous run got to.

A third case is steps the saved run knows about that the workflow file no longer defines — you renamed or deleted a step and then chose to resume anyway at the [changed-file prompt](#workflow-file-changed):

```
awman: The saved run has steps this workflow no longer defines: publish. Dropping them.
```

These are dropped rather than reset. They can never run again — the step graph is what decides what runs, and it has never heard of them — but they would still count against the run ever being finished, leaving it to end on "no ready steps remaining" instead of completing.

---

## Parallel workflows

A workflow's steps don't have to run one at a time. Any steps that share the same [`depends_on`](#step-fields) set — meaning neither depends on the other — form a **parallel group**, and awman runs them concurrently, each in its own container. This section covers how many agents run at once, how the engine schedules them, and how stuck detection, yolo mode, and the control board behave when more than one agent is active.

For how parallel containers appear on screen, see [Using the TUI](02-using-the-tui.md#parallel-containers) and [Parallel agents in interactive CLI mode](09-api-and-remote-mode.md#parallel-agents-in-interactive-cli-mode).

### What parallelism means here

Consider a workflow where `tests` and `docs` both depend only on `implement`, and nothing depends on either of them:

```
implement → tests
          → docs
       → review (depends on tests, docs)
```

`tests` and `docs` form a parallel group: once `implement` finishes, both become eligible to run, and awman launches both at once instead of waiting for one to finish before starting the other. `review` still waits for both to complete, since it depends on them.

This is entirely driven by your workflow file's `depends_on` graph — you don't opt into parallelism explicitly. Any steps whose dependencies are satisfied at the same time run together, up to the concurrency cap described below.

---

### Configuring `workflows.maxConcurrentSteps`

`workflows.maxConcurrentSteps` caps how many containers can run at once, machine-wide or per-repo. An interactive final group is the exception: all remaining agents start together so they stay available for review. It's a plain [config key](07-configuration.md#reference-all-keys), so it follows the same precedence as everything else:

```
--set  >  AWMAN_WORKFLOWS_MAX_CONCURRENT_STEPS  >  repo config  >  global config  >  unlimited
```

```sh
awman config set workflows.maxConcurrentSteps 3            # this repo
awman config set workflows.maxConcurrentSteps 2 --global   # every project on this machine
awman exec workflow workflow.toml --set workflows.maxConcurrentSteps=4   # this run only
```

Left unset at every level, there is **no cap** — every step whose dependencies are satisfied launches immediately. In practice you'll usually want a cap that matches your machine's CPU/memory headroom and your Docker daemon's capacity, since each parallel step is a full container running its own agent.

A `workflows.maxConcurrentSteps` of `1` runs steps one at a time, except for an interactive final group held for review. `0` is rejected — if you want sequential execution, set the field to `1`.

> The same key is also the cap the leader agent is told about when it *designs* a `--dynamic` workflow, and what the engine enforces at run time for any workflow, dynamic or not, subject to the interactive final review exception above.

---

### How the engine schedules steps

When a parallel group becomes ready, awman launches as many of its steps as the concurrency cap allows, in the order they appear in the workflow file. Any remaining steps in the group wait in a queue.
The next stage starts only after every step in the current stage has succeeded or been explicitly skipped, including any failed steps you choose to retry.

- **A slot frees up** whenever a running step finishes successfully. The next queued step (in file order) starts immediately into that slot.
- **A step that fails** without `abort_on_failure` stops new steps from being queued into the group, but lets its already-running siblings keep going until they finish; you're then prompted the same way you would be for a sequential failure.
- **A step with `abort_on_failure = true` that fails** kills every other active step in the group immediately and cancels anything still queued — the same all-stop behavior `abort_on_failure` has always had, just applied to every running peer at once instead of a single step.

If a workflow resumes from a saved state mid-group, any steps that were interrupted are replayed; steps that had already succeeded stay succeeded.

---

### Stuck and yolo behavior, per container

Every running container is tracked independently — one noisy or slow agent never masks or delays detection on its siblings.

- **Stuck detection (yolo off):** if a non-reporting container produces no output for the configured timeout (30 seconds by default), that container alone is marked stuck. Its siblings keep running unaffected. The stuck container's slot stays occupied — no new step launches into it — until you switch to it and send Ctrl-C to kill it, at which point its slot frees up like any other completion. A reported `working` state suppresses this silence detection.
- **Yolo mode:** each non-reporting container gets its own independent 60-second silence countdown. For reporting agents, `done`/`idle` starts a 10-second completion countdown; `blocked` starts a 60-second fail countdown in unattended runs, while `error` leaves the container running for repair. Neither problem status advances to a later step. In a non-final group, expiry kills that container, advances its step, and starts the next queued step if there is one. In an interactive final group, agents stay alive after either silence or completion countdowns expire, and the control board opens after all members have reached review readiness or exited naturally. The same final review applies without yolo, immediately after every member reports completion, becomes stuck, or exits. An interactive final group starts all its members together even when `maxConcurrentSteps` is lower than the group size, so each remains available for review.

**Where the countdown appears in the TUI:** a yoloing container that is *not* the focused one shows its countdown in its minimized status bar (`Yolo in Ns`, which does not change the bar's colour — see [Using the TUI: Parallel containers](02-using-the-tui.md#parallel-containers)). If it's the focused container, the countdown instead opens the same modal dialog a single container shows. Pressing **Ctrl-S** to rotate focus away closes that modal — the countdown itself keeps running in the background regardless — and rotating back onto a container still counting down reopens the modal automatically.

See [Permission modes](03-agent-sessions.md#permission-modes) for the general countdown behavior this builds on.

---

### The workflow control board with multiple agents running

Opening the control board (**Ctrl-W** in the TUI) while more than one agent is running scopes its actions to whichever container is currently **focused** — the one you'd switch to with Ctrl-S. The board makes this explicit: it names the focused step and shows how many peers are still running.

Restart, cancel-to-previous and next act on the group as a whole, and the board labels them that way: **↑ Restart group / agent**, **← Back (cancel group)**, **→ Next (cancel group)**. When only one member remains active and all its peers have succeeded, Next reads **Next (complete current group)**. The other actions are scoped as follows:

| Action | Behavior with active peers |
|---|---|
| Restart current step | Asks whether to restart the **whole group** or a **single agent**. Whole group: every running container is stopped and the entire group starts again from scratch, including agents that already finished. Single agent: pick any member of the group (running, finished, failed or still queued). That agent restarts in a fresh container while the others keep running. |
| Cancel to previous step | Asks you to confirm cancelling the **entire group**. If you confirm, every running container in the group is stopped and the workflow goes back to the step or group the group depends on. That step and everything after it runs again. Not available for a group with nothing before it. |
| Next | While several members are unfinished, asks you to confirm cancelling the **entire group**. If you confirm, every running container is stopped, unfinished members are marked skipped, and the workflow moves on. When only one member remains active and all peers succeeded, Next stops that member and marks it succeeded, completing the group directly. |
| Finish workflow | Available after every member of the final group reaches review readiness. Stops all live agents in that group before teardown. Otherwise disabled while peers are running. |
| Pause | Always available — suspends the whole workflow, killing every active container in the group. |
| Abort | Always available — same, but marks the workflow aborted rather than paused. |

When an action is unavailable, the reason is shown alongside it rather than just being greyed out silently.

In a final group, dismissing the review board leaves every agent running. Use Ctrl-S to switch among their containers, then Ctrl-W to reopen the board and finish. If you prompt an agent and it reports `working` again, Finish becomes unavailable and the board does not open automatically until every remaining agent returns to `done` or `idle`. Earlier groups keep their usual per-step controls.

**Retrying a failed step mid-group.** If a step in the group fails while its peers are still running, opening the control board (Ctrl-W) adds a red `[r] Retry failed step '<name>'` line below the arrow options. Press **r** to relaunch that step immediately, alongside the peers that are still running. If more than one step has failed, the board offers the earliest failure first. Any failure you don't retry this way still gets its usual recovery board after the whole group finishes.

---

## Bundled examples

`aspec/workflows/` contains ready-to-use workflow files:

| File | Description |
|------|-------------|
| `implement-hard.toml` | Five steps: a Codex review of the work item's plan → implement → tests + docs (parallel) → an interactive review. Pins a model per step and mounts `context(workflow)` for every step |
| `implement-pr.toml` | Four steps (implement → tests + docs (parallel) → review), plus teardown steps that run tests, commit, push the branch over `ssh()`, and open a pull request |
| `dependency-upgrade-pr.toml` | Two steps (security audit → version audit) that upgrade vulnerable dependencies first, then take available updates; teardown runs tests, commits, pushes and opens a PR |

---

## Edge cases

| Situation | Behaviour |
|-----------|-----------|
| Cycle in `depends_on` graph | Error before any agent runs |
| Unknown `depends_on` step name | Error at parse time |
| Unknown agent name in `agent` field | Error before any containers run |
| Missing agent image (static workflow) | Prepare it with `awman ready --agent <name>` before the run |
| Missing agent image (dynamic workflow) | Built from `.awman/Dockerfile.<agent>` before the first step; a failed build stops the run (not a repair-loop error) |
| `--agent` flag + step with explicit `agent` field | Step's `agent` value wins; `--agent` is only the default for unspecified steps |
| `--model` flag + step with explicit `model` field | Step's `model` value wins; `--model` is only the default for steps without a `model` field |
| `model` combined with `agent` in the same step | Independent overrides; agent resolved first, then model |
| `model` field with no value | Treated as absent; agent launches with its built-in default or `--model` flag value |
| Invalid model name in `model` field | Passed verbatim to the agent; the agent surfaces its own error |
| Resume with a different `--agent` or `--model` flag | Steps that name their own `agent`/`model` (or inherit the workflow's top-level one) are unchanged; the flags apply to the remaining steps, as on a fresh run |
| Parallel steps with different agents | Each step runs in its own container — no cross-step sharing |
| Current step and next step use the same agent | "Same container" (**↓**) option available as usual |
| Current step and next step use different agents | "Same container" option greyed out (TUI) or skipped (CLI) with explanation |
| Empty workflow file | Rejected with a helpful message |
| Unsupported file extension (e.g. `.json`) | Error: `unsupported workflow format: expected .toml, .yml, or .yaml` |
| Markdown workflow file (`.md`) | Error: `Markdown workflow files are no longer supported. Convert to TOML (.toml) or YAML (.yaml/.yml).` |
| TOML/YAML step missing `name` field | Parse error including the step index |
| TOML/YAML step missing `prompt` field | Parse error including the step name (or index if unnamed) |
| Empty `[[step]]` / `steps:` array | Error: `"workflow file contains no steps"` |
| `depends_on` as bare YAML string instead of sequence | Parse error; must be a YAML sequence |
| Unknown field in TOML/YAML step (e.g. `dependson`) | Parse error; typos are not silently dropped |
| Uppercase field name in TOML/YAML (e.g. `Name:`) | Parse error; field names must be lowercase |
| Setup step with invalid type | Parse error; type must be one of the supported step types |
| Teardown step with invalid type | Parse error; type must be one of the supported step types |
| `create_pull_request` step but `gh` not in base image | Prerequisite check reports the missing tool before workflow execution |
| `poll_ci` with no CI run for HEAD yet | Keeps waiting for the first 3 attempts, then fails with "no CI run found for this branch/commit" |
| `poll_ci` and runs for older commits | Ignored; only runs for the current HEAD commit count |
| `poll_ci` without a granted token | Uses an authenticated host `gh` login for `github.com` remotes; otherwise the prerequisite check reports the missing credential before the run starts |
| `poll_ci` when CI fails | Step fails with the failed runs; an `on_failure` agent gets the failed jobs, steps and log tails |
| Step with `on_failure` block | When step fails, launches a remediation agent; retries the step after agent completes; see [Step remediation](#step-remediation-with-on_failure) |
| Step with `on_failure` and `max_attempts = 0` | Parse error; `max_attempts` must be ≥ 1 |
| `on_failure` agent exits with error | Agent exit code is ignored; the original step is retried regardless |
| `on_failure` exhausts `max_attempts` | Step is marked failed; the phase continues (or stops if `abort_on_failure = true`) |
| `abort_on_failure = true` + `on_failure` block | Remediation loop runs first; only if all attempts fail does abort trigger |
| Setup step fails without `abort_on_failure` | Failure is recorded; the remaining setup steps and the main steps still run |
| Setup step fails with `abort_on_failure` | Main steps and teardown are skipped, even with `teardown_on_failure = true` |
| Teardown step fails | Error is logged and the next teardown step runs, unless the failed step sets `abort_on_failure`; the run ends "completed but teardown failed" (exit 1) |
| Setup or teardown step with `on_failure` fails | Failed command's stdout/stderr is automatically captured to a `setup-failure-<step>.txt` / `teardown-failure-<step>.txt` file and referenced in the remediation agent's prompt — see [Automatic failure output capture](#step-remediation-with-on_failure) |
| Retried setup or teardown step fails again during remediation | The captured output file is overwritten with the latest attempt's stdout/stderr |
| `checkout_create_branch` with no remote configured | Falls back to local branch creation from HEAD or specified `base` |
| `run_script` step with non-existent path | Step fails with file-not-found error |
| Setup interrupted and resumed | Full setup phase re-runs from the beginning; steps should be idempotent |
| Work item file not found | Error before loading the workflow |
| Workflow file not found / unreadable | Clear error with the file path |
| Agent step fails mid-workflow | The [step-failure control board](#when-a-step-fails) opens (unattended runs retry the step once) |
| Very long step names | Truncated to 12 characters with `…` in the TUI Workflow Overview |
| Large parallel group | Minimized: one `N steps…` box. Maximized: overflow shown as `+ N more…`; scroll with the mouse wheel |
| Large number of sequential steps | Workflow Overview scrolls horizontally; scroll with **Shift+←/→** or the mouse wheel |
| **d** pressed; auto-popup suppressed | Auto-open skipped until workflow advances; Ctrl+W still works |
| Container window maximized (auto-open) | Dialog opens over the maximized terminal; input routes to dialog |
| Another dialog already open | Auto-open waits until it is dismissed; **Ctrl+W** dismisses it and opens the board |
| Step silent on a background tab (non-yolo) | Auto-open deferred; control board appears when you switch to that tab |
| Step silent on a background tab (yolo) | Live countdown shown in tab bar; dialog opens when you switch to the tab; workflow auto-advances when countdown expires |
| Esc dismissed; container still silent | Timer resets; the board re-opens after another 30 s of silence |
| Output resumes before the 30 s threshold | Stuck state clears; auto-open does not trigger |
| User actively scrolling on active tab | Stuck timer suppressed; control board does not open while user is engaged |
| User becomes idle after scrolling | Timer starts from the idle moment; control board opens after 30 s of silence |

---

[← Security & Isolation](04-security-and-isolation.md) · [Next: Dynamic Workflows →](06-dynamic-workflows.md)
