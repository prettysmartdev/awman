# awman Workflow File Format

This document describes the complete format for awman workflow files (`.toml` or `.yaml`/`.yml`).
A workflow file defines a multi-agent pipeline: an optional setup phase, a directed graph of
agent steps, and an optional teardown phase.

---

## File Format

Workflows are written in TOML or YAML. The file extension determines the parser:
- `.toml` — TOML format (recommended; shown throughout this document)
- `.yaml` / `.yml` — YAML format (identical fields, different syntax)

`.md` and `.json` are not supported.

Values written as `<like this>` in the examples below are placeholders, not valid values.
Replace `<agent>` and `<model>` with names from the Available Agents listing in your prompt,
and replace the placeholder shell commands with the project's real ones.

---

## Top-Level Fields

```toml
title = "My Workflow"          # Optional. Human-readable name shown in the UI.
# name = "My Workflow"         # Alias for title.

agent = "<agent>"              # Optional. Default agent for all steps. Overridden per-step.
model = "<model>"              # Optional. Default model for all steps. Overridden per-step.

overlays = ["skill(*)", "env(API_KEY)"]  # Optional. Applied to every agent step.

teardown_on_failure = false    # Optional. Default: false. When true, teardown steps run
                               # even if a workflow step fails.
```

---

## Prompt Template Variables

Prompts in `[[step]]` entries support template substitution. Variables are replaced before
the prompt is sent to the agent:

| Variable | Expands to |
|---|---|
| `{{work_item_number}}` | Minimum-four-digit number for numbered work items (e.g. `0042`); Linear identifier (e.g. `ENG-123`) for Linear items; empty otherwise |
| `{{work_item}}` | Bare number when available (e.g. `42`), otherwise the stable work item key |
| `{{work_item_key}}` | Stable identity used for state and resume |
| `{{work_item_title}}` | Work item title |
| `{{work_item_content}}` | Full text content of the work item file |
| `{{work_item_section:[Section Name]}}` | Content of a named H1 or H2 section within the work item file |

Example:
```toml
prompt = """
Implement work item {{work_item_number}}.

Edge cases to handle:
{{work_item_section:[Edge Case Considerations]}}
"""
```

Substitution only applies when `--work-item` is passed to `awman exec workflow`. Missing
variables expand to empty strings and produce a warning.

---

## Setup Steps (`[[setup]]`)

Setup steps run sequentially on the host machine before any agent step is launched.
They do not run inside agent containers.

**Important constraint:** `skill()` and `skills()` overlays are not valid on setup steps —
those overlay types require an agent container and are only valid on `[[step]]` entries.

### `run_shell`
Run a shell command on the host.
```toml
[[setup]]
type = "run_shell"
command = "<the project's dependency-fetch command>"
# env = { VAR = "value" }   # Optional environment variables for this command.
# abort_on_failure = true    # Optional. Default: false. Stop workflow on non-zero exit.
```

### `run_script`
Run a script file on the host.
```toml
[[setup]]
type = "run_script"
path = ".awman/scripts/setup.sh"   # Relative to the repo root.
# env = { VAR = "value" }           # Optional.
# abort_on_failure = true            # Optional. Default: false.
```

### `checkout_create_branch`
Create and check out a new git branch.
```toml
[[setup]]
type = "checkout_create_branch"
branch = "feature/my-feature"
# base = "main"   # Optional. Branch to base off. Defaults to current HEAD.
```
Note: dynamic workflows always run inside an isolated worktree, which is
already on its own branch — this step would be skipped with a warning.
Do not include it in dynamic workflows.

### `pull_branch`
Pull a remote branch.
```toml
[[setup]]
type = "pull_branch"
# remote = "origin"   # Optional.
# branch = "main"     # Optional.
```

### `clone_repo`
Clone a git repository into the working directory.
```toml
[[setup]]
type = "clone_repo"
url = "https://github.com/example/repo.git"
# branch = "main"        # Optional.
# into = "subdir-name"   # Optional. Target directory name. Defaults to repo name.
# conflict_mode = "skip" # Optional. What to do if the target dir already holds a
                         # clone of this url: "skip" (default; log and succeed),
                         # "replace" (delete and re-clone), or "error" (fail).
```

### `poll_ci`
Wait for CI to pass before proceeding.
```toml
[[setup]]
type = "poll_ci"
# interval_secs = 60   # Optional. How often to poll. awman chooses a default if omitted.
# max_retries = 20     # Optional. Maximum number of poll attempts.
```

### Setup step `on_failure`
Any setup step can define an `on_failure` remediation block. When the step fails, awman
launches an agent with the given prompt to attempt a fix, then re-runs the step. This
repeats up to `max_attempts` times.

```toml
[[setup]]
type = "run_shell"
command = "<the project's build command>"

[setup.on_failure]
prompt = "The build failed. Fix the compilation errors and make it pass."
# agent = "<agent>"          # Optional. Defaults to workflow/repo default.
# model = "<model>"          # Optional.
max_attempts = 2             # Required. Must be >= 1.
```

---

## Agent Steps (`[[step]]`)

Agent steps run inside isolated Docker containers. The `name` and `prompt` fields are required.

```toml
[[step]]
name = "step-name"                 # Required. Unique name for this step.
prompt = "Do the specified work."  # Required. Sent to the agent as its initial task.

depends_on = ["other-step"]         # Optional. List of step names that must complete first.
                                    # Steps with no depends_on run in parallel with other
                                    # independent steps.

agent = "<agent>"                   # Optional. Overrides workflow-level agent for this step.
model = "<model>"                   # Optional. Overrides workflow-level model for this step.

overlays = ["skill(*)", "ssh()"]    # Optional. Merged with workflow-level overlays.

abort_on_failure = false            # Optional. Default: false. When true, the entire
                                    # workflow aborts if this step fails.

# Named projects only (see "Repositories in a named project"):
# repo = "web"                      # Optional. Working-directory repository.
# repos = ["web"]                   # Optional. Repositories mounted for this step.
```

Steps with `depends_on` run after all named dependencies complete successfully. Steps with
no `depends_on` may run in parallel with each other (subject to the configured worker count).

### Parallel branches and joins

This is dependency syntax for a hypothetical file-format change, not a prescribed
workflow shape. `update-parser` and `update-writer` can start together because they
own separate modules. `roundtrip-integration` waits for both; two independent tasks
can then start after that join. Use a different graph when the actual work has
different file ownership or dependencies.

```toml
[[step]]
name = "update-parser"
prompt = "Update the parser module for the new format and verify its focused tests."

[[step]]
name = "update-writer"
prompt = "Update the writer module for the new format and verify its focused tests."

[[step]]
name = "roundtrip-integration"
depends_on = ["update-parser", "update-writer"]
prompt = "Add and run cross-module roundtrip checks for the new format."

[[step]]
name = "compatibility-check"
depends_on = ["roundtrip-integration"]
prompt = "Check old-format fixtures against the completed roundtrip behavior."

[[step]]
name = "format-guide"
depends_on = ["roundtrip-integration"]
prompt = "Update the user guide for the now-verified format behavior."
```

The first two steps form one parallel stage; the last two form another. The join
waits for both inputs. A branch may contain its own chain of dependent steps.
All branches still share one checkout, so parallel steps must not edit the same
files, and available worker capacity may limit how many actually run at once.

When the run uses a settings profile, it serves one agent at a time: steps that can
run at the same time must not use the same agent with the same profile. awman
rejects such a workflow with an error naming both steps; fix it with `depends_on`
or by giving one step a different `agent`.

---

## Teardown Steps (`[[teardown]]`)

Teardown steps run sequentially on the host machine after the last agent step completes.
When `teardown_on_failure = true` at the top level, these also run if the workflow fails.

**Same constraint as setup:** `skill()` and `skills()` overlays are not valid here.

### `run_shell`
```toml
[[teardown]]
type = "run_shell"
command = "<the project's test command>"
# env = { CI = "true" }     # Optional.
# abort_on_failure = true    # Optional. Default: false.
```

### `run_script`
```toml
[[teardown]]
type = "run_script"
path = ".awman/scripts/post-workflow.sh"
```

### `commit_changes`
Commit all staged (or all) changes.
```toml
[[teardown]]
type = "commit_changes"
message = "Implement {{work_item_number}}"   # Prompt templates are supported here.
add_all = true                               # Optional. Default: false. Stage all changes.
```

### `push_branch`
Push the current branch to a remote.
```toml
[[teardown]]
type = "push_branch"
# awman supplies the configured SSH key or token automatically.
# remote = "origin"       # Optional.
# branch = "HEAD"         # Optional.
```

### `create_pull_request`
Open a pull request via the GitHub API.
```toml
[[teardown]]
type = "create_pull_request"
# awman supplies the GitHub token automatically.
# title = "Implement {{work_item_number}}"  # Optional.
# body = "Automated PR."                   # Optional.
# base = "main"                            # Optional. Target branch. Defaults to repo default.
```

### `poll_ci`
```toml
[[teardown]]
type = "poll_ci"
# interval_secs = 30
# max_retries = 30
```

### Teardown step `on_failure`
Same as setup `on_failure` — remediation agent + retry loop.
```toml
[[teardown]]
type = "run_shell"
command = "<the project's test command>"

[teardown.on_failure]
prompt = "Tests are failing. Fix them."
max_attempts = 3
```

---

## Repositories in a named project (`repo`, `repos`)

Only when the session is in a named project with several bound repositories. Mounted
repositories appear at `/workspace/repos/<slug>`; the project section of your own prompt lists
the slugs. In any other session both fields are an error.

Every agent step, setup entry and teardown entry accepts:

```toml
repo = "web"              # Optional. Working directory and the repository a Git action
                          # (commit_changes, checkout_create_branch, clone_repo) targets.
                          # Default: the primary repository.
repos = ["web", "api"]    # Optional. The repositories mounted for this entry (and its
                          # on_failure agent). Default: all bound repositories.
                          # Must include `repo` (or the primary when `repo` is omitted).
```

- Use `repos` to keep a step away from repositories it does not need. A repository left out is
  not mounted at all for that entry; do not try to reach it through `dir()` overlays.
- `repos` must not be empty, repeat a slug or name an unbound slug; such a workflow is rejected
  and returned to you to fix.
- Every bound repository still gets its own worktree for the run, whatever the entries mount.
- `pull_branch` and `poll_ci` act on the primary only. `push_branch` and `create_pull_request`
  for another repository need a human-approved `publication` block, which a generated workflow
  cannot request: generate them for the primary only (omit `repo`).

---

## Overlays

Overlays mount additional resources into agent containers. They are specified as strings in
a list and can appear at the workflow level (`overlays = [...]` at the top), per `[[step]]`,
or per `[[setup]]`/`[[teardown]]` (except `skill()` overlays, which are step-only).

Overlays from all scopes are merged; the most restrictive permission wins on conflicts.

### `dir()` — mount a host directory
```
dir(/host/path:/container/path)
dir(/host/path:/container/path:ro)
dir(/host/path:/container/path:rw)
```
Bare `host:container` and `host:container:perm` forms are also accepted.

### `skill()` — mount an agent skill directory
Valid on `[[step]]` entries only (not setup or teardown).
```
skill(*)         # Mount all skills for the selected agent.
skill(lint)      # Mount only the "lint" skill.
```

### `ssh()` — mount SSH credentials
```
ssh()
```
Mounts `~/.ssh` read-only into the container. Useful for `push_branch` teardown steps.

### `env()` — pass an environment variable
```
env(GITHUB_TOKEN)
env(API_KEY)
```
Reads the named variable from the host environment and injects it into the container.

### `context()` — mount an awman context directory
```
context(global)      # ~/.awman/context/global/
context(repo)        # <git-root>/.awman/context/
context(workflow)    # Workflow-run-scoped context directory (read-write by default)
context(repo:ro)     # Read-only variant
context(repo:rw)     # Explicit read-write (default)
```
Context directories persist across agent steps within a workflow run (for `workflow` scope)
and across runs (for `global` and `repo` scopes). The `workflow` scope context is created
fresh for each workflow invocation.

---

## Step Per-Entry Flags

Both `[[setup]]` and `[[teardown]]` entries support:

| Field | Type | Default | Description |
|---|---|---|---|
| `overlays` | `[string]` | none | Overlays for this step (note: `skill()` not valid on setup/teardown) |
| `abort_on_failure` | bool | `false` | Stop the workflow if this step fails |
| `on_failure` | table | none | Remediation config (see above) |

`[[step]]` entries support:

| Field | Type | Default | Description |
|---|---|---|---|
| `name` | string | **required** | Unique step identifier |
| `prompt` | string | **required** | Initial task sent to the agent |
| `depends_on` | `[string]` | `[]` | Step names that must complete first |
| `agent` | string | workflow default | Agent container for this step |
| `model` | string | workflow default | Model for this step |
| `overlays` | `[string]` | none | Step-level overlays (merged with workflow overlays) |
| `abort_on_failure` | bool | `false` | Abort workflow on step failure |

---

## Focused Workflow Example

A workflow must have at least one `[[step]]`. For a small work item, one
agent can make the change and verify it in the same step:

```toml
[[step]]
name = "change-and-verify"
prompt = """
Read work item {{work_item_number}}. Make the focused change, update the
tests for the affected behavior, and run the relevant project checks.

Work item content:
{{work_item_content}}
"""
```

---

## Practical Tips for Dynamic Workflow Design

When designing a workflow for a specific work item, consider:

1. **Read the work item carefully** — use `{{work_item_content}}` in your first step's
   prompt, or pull specific sections with `{{work_item_section:[Section Name]}}`

2. **Parallelize independent work** — omit `depends_on` only when steps can start
   independently and their file edits cannot conflict; join branches before work
   that needs all of their outputs

3. **Use `abort_on_failure`** on critical validation steps or `run_shell` checks
   that must pass before the workflow can continue

4. **Use `on_failure` remediation** on `run_shell` teardown steps that run the test suite —
   this gives an agent a chance to fix failures before the workflow aborts

5. **Keep prompts specific** — reference the work item number, paste relevant spec sections,
   and give the agent precise success criteria rather than open-ended instructions

6. **Match model to task complexity** — select from the listed models for each
   step's actual work; omit `model` when the agent has no listed models

7. **Teardown for automation** — include `commit_changes`, `push_branch`, and
   `create_pull_request` only when the run should publish its result and the
   prerequisites are available; awman supplies their credentials automatically

---

## Projects With Several Repositories (`repo`)

When the run belongs to a named awman project, every bound repository is mounted
in every container at `/workspace/repos/<slug>`, and each container starts in
the primary repository. Your system prompt lists the slugs and paths. Outside a
named project there are no slugs and `repo` is an error.

Any `[[step]]`, `[[setup]]` or `[[teardown]]` entry may set `repo = "<slug>"` to
start in that repository instead. All repositories stay mounted; only the
working directory changes.

```toml
[[step]]
name = "update-client"
repo = "<slug>"           # Optional. A bound repository slug; default: the primary.
prompt = "Update the client for the new API."

[[teardown]]
type = "commit_changes"
repo = "<slug>"           # Commit that repository's changes.
message = "Update the client"
```

Each repository has its own Git history; there is no cross-repository commit.
`pull_branch`, `poll_ci` and automatic merge/push/pull-request finalization
operate on the primary repository only. Explicit secondary `push_branch` and
`create_pull_request` steps require the separate authorization described below.
Retained secondary checkouts are reported with their location at the end of the run.

### Explicit publication of a secondary repository

Automatic merge, push and pull-request creation apply to the primary repository.
A named-project teardown may explicitly publish another bound repository:

```toml
[[teardown]]
type = "push_branch"
repo = "web"
abort_on_failure = true
[teardown.publication]
remote = "https://github.com/example/web.git"
token_env = "WEB_PUBLISH_TOKEN"

[[teardown]]
type = "create_pull_request"
repo = "web"
title = "Update web"
base = "main"
[teardown.publication]
remote = "https://github.com/example/web.git"
token_env = "WEB_PUBLISH_TOKEN"
```

`repo` selects a binding; it grants no credential authority. The publication
block requests a separate owner consent for the stated binding, remote and
operation for this run. Declining or running unattended grants nothing. Resume
asks again. The current configured remote must still match the request exactly.
Use a distinct token for the secondary; the primary token is never a fallback.
Token-command and SSH secondary publication are currently refused. Dirty
checkouts, missing remotes and unavailable grants remain unpublished, with the
retained checkout reported. A retry checks for the same pushed head or an
existing pull request before writing. Secondary checkouts remain retained even
after an explicit publication; they are not automatically merged or removed.
