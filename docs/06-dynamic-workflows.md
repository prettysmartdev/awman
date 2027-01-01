# Dynamic Workflows

Dynamic workflows let you run `exec workflow --dynamic` without writing a workflow file yourself. Instead of authoring a `.toml` or `.yaml` file by hand, a "leader" agent is launched inside a container to design a purpose-built `workflow.toml` tailored to your work item. Once the leader finishes, awman validates its output and immediately executes the generated workflow — all in one command.

---

## When to use

Dynamic workflows are useful when:

- You have a work item spec and want awman to figure out the right set of steps without manual workflow authoring
- You want a custom workflow per work item rather than reusing a generic template
- You're running in fully autonomous mode and want end-to-end execution from a single command

Every built-in agent can be the leader or run steps; the `--yolo` that dynamic mode implies is enough for all of them. [`aw`](03-agent-sessions.md#aw-agent-wasm) also needs a manifest. If that is in your repository, awman asks you to approve it in the run's worktree before it builds images. An unattended run cannot ask and fails, so approve it first with `awman ready --agent aw`.

Dynamic mode always implies `--yolo`, `--worktree`, and a `context(workflow)` overlay. Local runs use an isolated Git worktree; remote sessions reuse their isolated clone. The leader and workflow steps share a context directory for coordination. The leader can read the repository's Git history in its worktree, but its Git directory is mounted read-only: the leader designs the workflow and never commits. Generated steps work in the live worktree with the shared Git directory laid out so that worktree linkage is read-only; see [Git in agent containers](04-security-and-isolation.md#git-in-agent-containers) for what that means for `git worktree` commands inside a step. A generated workflow or step that lists `docker()` only requests it: host Docker access is granted only by `--overlay 'docker()'` or your global config, and a request without a grant runs without it and warns.

---

## Quick start

```sh
# Let awman design and run a workflow for work item 42
awman exec workflow --dynamic --work-item 42

# Same, but use a more capable leader agent
awman exec workflow --dynamic --work-item 42 --leader claude::claude-opus-4-8
```

`--work-item` is required with `--dynamic`. Without it, awman cannot provide the leader agent with the work item it is designing the workflow for, and the command fails before launch.

## Work item inputs

Pass a local work item or an external reference through the same flag:

```sh
# A local numbered file, using workItems.source = "local"
awman exec workflow --dynamic --work-item 42

# Explicit GitHub issue, independent of the configured default
awman exec workflow --dynamic --work-item github:42

# Explicit Linear issue, independent of the configured default
awman exec workflow --dynamic --work-item linear:ENG-123

# Explicit local path
awman exec workflow --dynamic --work-item docs/requests/import.md
```

A bare value is resolved according to `workItems.source`: `local` looks in
`workItems.dir`, `github` looks on the repository's GitHub `origin`, `linear`
accepts a Linear identifier such as `ENG-123`, and `http:<name>` uses that
globally configured HTTP provider. With Linear selected, a bare number such
as `42` is invalid; use the issue identifier. Explicit local paths, GitHub
references (`github:<N>`, `#<N>`, `owner/repo#N`, or a GitHub issue URL),
Linear identifiers/UUIDs/URLs, and HTTP provider IDs or URLs select their
source directly. A missing or unreadable item is an error; dynamic workflows
do not start without their required input. See [Work item source configuration](07-configuration.md#work-item-sources).

For ordinary `exec workflow` runs, the resolved item's content is available
to workflow templates as `{{work_item_content}}`; numbered items also
provide `{{work_item_number}}` and `{{work_item}}`. Use
`{{work_item_section:[Name]}}` to include a named section. These variables
come from the resolved work item, whether it is local or remote. For Linear
items, `{{work_item_number}}` expands to the human identifier, such as
`ENG-123`, rather than a numeric team-local issue number.

## Workflow prerequisites

Dynamic workflows check all prerequisites in one pass before starting the leader: its image, the images of every agent available to it, workflow credentials, Git requirements and container tools. A resumed run checks the saved workflow’s concrete requirements instead. The checks appear together in one prerequisite review; continuing prepares the approved requirements before any agent starts. `--check-prerequisites` displays that report and exits without starting the leader.

An interactive dynamic run also shows the **Branch and worktree names** block at the top of that review, whether or not any check needs attention. The work item supplies the name, for example `awman/0042-tend-the-orchard` in the folder `awman-0042-tend-the-orchard`, built with your [naming settings](07-configuration.md#branch-and-worktree-names). Press **Enter** to accept every name as shown, **n** to edit branch/worktree names in one editor for all repositories, or **Esc** to cancel before anything is created. The editor, warnings for names already in use and the correction flow are the same as for a static workflow; see [Branch and worktree names](05-workflows.md#branch-and-worktree-names). Runs without a person at the keyboard take the suggested name, or the next free numeric suffix, and report what they used.

A name belongs to the run once it is created. When you re-run a failed dynamic workflow, the saved run keeps its branch and worktree even if the work item's title or your naming settings have changed since, and the existing names are shown rather than rebuilt.

The leader receives a summary of the available workflow credentials and tools, so it can plan around them. After awman validates the generated workflow, it narrows the grants to the needs that workflow actually uses: unused grants are dropped, and any newly introduced requirement remains unavailable. No further prerequisite or image-setup dialog opens after the leader, and generation cannot authorize new credentials or image builds. When unresolved requirements use `--prerequisite-unresolved fail`, awman stops before executing the generated workflow. See [Workflow prerequisite checks](05-workflows.md#workflow-prerequisite-checks) for the available choices and credential behavior.

Before launching the leader, awman checks that the project has a Dockerfile
for the selected leader and every agent configured for the dynamic workflow.
If one is missing, the command fails with an error naming each agent and its
expected `.awman/Dockerfile.<agent>` path, followed by an `init` action for
each one. For example:

```text
dynamic workflow references agents with no Dockerfile in the project:
  - "claude" (expected .awman/Dockerfile.claude)
Run init for each missing agent before retrying:
  awman init --agent claude
```

This check is read-only and runs before the leader starts, so it does not use
a leader repair attempt or create project files. In an API worker session,
run [`init` through the API](09-api-and-remote-mode.md#initialize-a-project)
(`POST /v1/worker/commands` with
`{"subcommand":"init","args":["--agent","claude"]}`) for every missing agent, commit every reported file marked
`"uncommitted": true`, then retry the dynamic workflow. Pull leases prepare
missing built-in agent Dockerfiles in their session clone before dispatch;
this preflight catches any Dockerfiles still missing afterwards.

---

## How it works

When you run `exec workflow --dynamic`, awman follows these steps:

1. **Validate flags** — checks for conflicts before doing any work (see [Flag rules](#flag-rules))
2. **Read the work item** — loads the work item file; fails immediately if it cannot be found or read
3. **Review names and prerequisites** — the review shows the branch and worktree names for the run, then all workflow requirements; agent images are prepared before the leader starts
4. **Set up the worktree** — creates an isolated Git worktree with the branch and folder you reviewed (the same path as `--yolo --worktree`); all subsequent agent work runs inside it
5. **Seed the context directory** — writes `workflow-usage.md`, including several inline examples, into the `context(workflow)` directory so the leader has reference material
6. **Launch the leader agent** — starts a container with a pre-built prompt describing the work item, available agents, and path conventions; the agent's job is to write a `workflow.toml` to the context directory
7. **Wait for the leader to finish** — stuck detection runs normally; after 30 seconds of silence the 60-second yolo countdown starts; when it expires (or you press `[n]`), the container is killed and awman reads the file
8. **Validate the workflow** — checks that `workflow.toml` is valid TOML, references only agents that exist in the project, and has all required fields; if validation fails, a repair agent is launched (see [Repair loop](#repair-loop))
9. **Execute the workflow** — runs the generated workflow exactly as if you had written it yourself and passed it to `exec workflow --yolo --work-item 42`

The leader may write in the context directory and, for API runs on runtimes with host directory mounts, `/awman/output`. The checkout is mounted read-only when the runtime supports it. A guard compares HEAD and source-file contents before and after the leader runs, including already dirty and untracked files; a change aborts the dynamic run before the generated workflow executes.

When a dynamic workflow runs through the API server, the leader and generated
agent steps can write machine-readable results and generated files under
`/awman/output`. All steps share the command's output directory. Parallel
steps should use a subdirectory named for the step (for example,
`/awman/output/tests/`) so their files do not collide. The API server exposes
these files through the [command outputs endpoints](09-api-and-remote-mode.md#list-and-retrieve-command-outputs).
The output directory has no hard quota and has the same disk exposure as the
workspace; its files are not redacted.

### Dynamic workflows in remote sessions

Dynamic workflows also run in [remote API sessions](09-api-and-remote-mode.md#create-a-session). A remote session already works inside its own throwaway clone, so no worktree is created: the leader and the generated workflow run against the clone, and the saved workflow and its progress live under the clone's `.awman/workflows/` until the session is closed. Nothing is squash-merged afterwards; the changes stay in the clone. Create the session with `push: true` to publish the session branch once the run succeeds.

---

## Choosing the leader agent

By default, the leader uses whatever agent is configured as the project default (from `.awman/config.json` or `~/.awman/config.json`), unless `workflows.dynamic.defaultLeader` is set (see [Configuring dynamic workflows](#configuring-dynamic-workflows) below). You can override this per invocation in two ways:

**`--leader agent::model`** — specify both the agent container and model for the leader:

```sh
awman exec workflow --dynamic --work-item 42 --leader claude::claude-opus-4-8
```

**`--model`** — use the default agent, but with a different model:

```sh
awman exec workflow --dynamic --work-item 42 --model claude-opus-4-8
```

When both `--leader` and `--model` are passed, `--leader` governs the leader agent entirely; `--model` still applies as the session-level default model for steps in the generated workflow.

The `--leader` value must be in `agent::model` format — exactly two components separated by `::`. Examples:

```
claude::claude-opus-4-8       # valid
claude::claude-sonnet-4-6     # valid
claude                        # invalid — missing ::model
::claude-opus-4-8             # invalid — missing agent
claude::opus::extra           # invalid — too many components
```

### Leader resolution order

When more than one source could determine the leader, awman applies this precedence:

1. `--leader agent::model` on the command line
2. `workflows.dynamic.defaultLeader` in repo config
3. `workflows.dynamic.defaultLeader` in global config
4. `--model`, applied to the project's default agent
5. No override — the project's default agent and model

`defaultLeader` governs both the leader's agent and model. A separate `--model` flag continues to set the session-level default model for the *generated workflow's* steps, but it does not override the model half of `defaultLeader`.

---

## Configuring dynamic workflows

Add a `workflows.dynamic` block to either the repo config (`.awman/config.json`) or the global config (`~/.awman/config.json`) to configure which agents and models the leader may schedule, set a default leader, and provide guidance. The step cap is the ordinary `workflows.maxConcurrentSteps` key.

```json
{
  "workflows": {
    "maxConcurrentSteps": 3,
    "dynamic": {
      "agentsToModels": {
        "claude": ["claude-opus-4-8", "claude-sonnet-4-6"],
        "codex": ["codex-mini-latest"]
      },
      "defaultLeader": "claude::claude-opus-4-8",
      "guidance": [
        "Never spawn more than two agents in parallel.",
        "Always include a validation step after each implementation step."
      ]
    }
  }
}
```

All of these keys are optional and independent.

### `agentsToModels`

Restricts the leader to a known, approved set of agents and models instead of everything discovered from `.awman/Dockerfile.<agent>` files. When set and non-empty, this list — not Dockerfile discovery — is what the leader prompt's "Available Agents and Models" section shows, so the leader only schedules steps against agents and models your team has vetted. A non-empty repo map replaces the global map.

- Every repo-map key must name an agent that has a `.awman/Dockerfile.<agent>` in the project. If any configured repo agent has no matching Dockerfile, the workflow fails immediately, before any container is spawned:

  ```
  Error: workflows.dynamic.agentsToModels references agents that have no Dockerfile in this repo: [foo, bar].
  Available agents: [claude, codex, cursor].
  Add a .awman/Dockerfile.<agent> for each missing agent, or remove it from agentsToModels.
  ```

- Global maps apply across projects, so a global entry without a matching Dockerfile in the current repo is skipped with a warning instead, and the workflow continues with the remaining entries:

  ```
  global workflows.dynamic.agentsToModels: skipping 'foo' — no Dockerfile in this repo
  ```

  If no global entry has a Dockerfile, awman falls back to Dockerfile discovery.

- Agent name matching is case-insensitive as a compatibility aid (`"Claude"` matches a `claude` Dockerfile), but the workflow always uses the lowercase agent name, and a warning is shown when a match only succeeds after case folding. Two configured keys that fold to the same agent (e.g. `"Claude"` and `"claude"`) is a configuration error, since awman won't guess which model list should win.
- An empty repo map (`{}`) is treated the same as omitting it and falls through to the global map. A repo that wants to use only its own agents instead of inheriting a global map must set a non-empty repo map listing the agents and models it allows.
- Each agent's model list must be non-empty, and no model name may be empty or whitespace-only; both are rejected when the config is loaded.

### `workflows.maxConcurrentSteps`

The cap on concurrently running steps — enforced by the engine for every workflow, and also the number the leader is told to plan around. Interactive final groups may exceed the cap so all remaining agents stay available for review:

```
Maximum concurrent steps advised: 3. Plan parallelism
accordingly.
```

The leader uses it as a hint when deciding how much of the workflow to run in parallel via `depends_on`, and the scheduler enforces it at run time, whatever the leader planned. Interactive final groups may exceed the cap so every remaining agent stays available for review. Must be `>= 1` if set; `0` is rejected when the config is loaded, since it would deadlock any workflow. See [Parallel workflows](05-workflows.md#parallel-workflows).

### `defaultLeader`

Sets the default leader agent and model, in the same `agent::model` format as `--leader` (see [Leader resolution order](#leader-resolution-order) above). A repo value takes precedence over a global value. Rejected at config-load time if the format is invalid, if either component is empty or has surrounding whitespace, or if the agent component isn't a valid agent name.

### `guidance`

A list of project-specific instructions the leader agent must always follow when it designs a workflow — constraints you'd otherwise have to repeat in every work item description (e.g. "never spawn more than two agents in parallel", "always include a validation step after each implementation step"). Each entry becomes one bullet in a "Developer Guidance" block injected into the leader prompt, right after the concurrency note:

```
## Developer Guidance
You MUST follow these project-specific instructions when building the workflow:
- Never spawn more than two agents in parallel.
- Always include a validation step after each implementation step.
```

- Omitting the field, or leaving it an empty array (`[]`), skips the block entirely — the leader prompt is unchanged.
- Each entry is capped at 1,000 characters, and each config file may list at most 50 entries; both are checked when the config is loaded. The combined global and repo list is also limited to 50 entries after duplicate entries are dropped. That limit is checked when the leader prompt is built (before the leader starts) and shown in `awman config show`; the error names both counts, so you can trim either file.
- An entry identical, after trimming whitespace, to an earlier one is dropped, including a repeat within the same file.
- Whitespace-only entries are rejected when the config is loaded.
- Each entry is rendered as exactly one bullet — any newlines inside an entry are flattened to spaces so a multi-line entry can't break the bullet list.

### Managing this config

`workflows.dynamic.defaultLeader` and `workflows.maxConcurrentSteps` are editable with `awman config set` / the TUI config dialog:

```sh
awman config set workflows.dynamic.defaultLeader claude::claude-opus-4-8
awman config set workflows.maxConcurrentSteps 3
```

`agentsToModels` is managed one agent at a time. On the command line, set an agent's comma-separated model list (or clear it with an empty value):

```sh
awman config set workflows.dynamic.agentsToModels.claude "claude-opus-4-8, claude-sonnet-4-6"
awman config set workflows.dynamic.agentsToModels.claude ""   # remove the mapping
```

In `awman config show` and the TUI config dialog, the map appears as a summary row plus one editable row per agent (`workflows.dynamic.agentsToModels.<agentName>`); in the TUI, **Ctrl+N** adds a new mapping and per-agent rows are edited inline — see [Using the TUI](02-using-the-tui.md#agentmodel-mappings-workflowsdynamicagentstomodels). See [Configuration](07-configuration.md#reference-all-keys) for the full field reference.

`guidance` is a list; on the command line, set the whole list with comma-separated entries (a later layer adds to the earlier ones, so a repo list extends the global one):

```sh
awman config set workflows.dynamic.guidance "Never spawn more than two agents in parallel."
awman config set workflows.dynamic.guidance "Always include a validation step after each implementation step." --global
awman config unset workflows.dynamic.guidance   # remove the list from this repo
```

In `awman config show` and the TUI config dialog, the list appears as a summary row (`workflows.dynamic.guidance`, showing the entry count or `(none)`) plus one editable row per entry (`workflows.dynamic.guidance.<index>`). In the TUI:

- **Ctrl+N** while a guidance row is selected appends a new entry — you only type the instruction text, since the index is assigned automatically.
- Existing entries are edited inline like any other field.
- Saving an **empty** value on an entry row removes it; remaining entries re-index automatically.

See [Using the TUI](02-using-the-tui.md#developer-guidance-list-workflowsdynamicguidance) for the walkthrough and [Configuration](07-configuration.md#reference-all-keys) for the full field reference.

#### In a named project

A [named project](07-configuration.md#editing-project-settings-in-the-tui) has its own layer between global and repo settings, edited in the TUI project editor (**Ctrl-E** on the project, then **Project settings**). Its `workflows.dynamic.agentsToModels` and `workflows.dynamic.guidance` rows exist even when nothing is configured yet:

- To map an agent to models, select `agentsToModels`, press **Ctrl+N**, type the agent name and press **Enter**, then type the models and press **Enter**. Write models as a comma-separated list or as a JSON array of strings: `claude-opus-4-8, claude-sonnet-4-6` and `["claude-opus-4-8", "claude-sonnet-4-6"]` are equivalent. The agent name may be one that has no Dockerfile yet. As in a file, the project's map replaces the global map as a whole, so a project that maps one agent offers the leader only that agent. Press **u** on an agent to remove its mapping, or on `agentsToModels` to remove the project's map and inherit again.
- To add guidance, select `guidance` and press **Ctrl+N**, then type one instruction and press **Enter**. An entry is stored exactly as typed, so commas, quotes and non-ASCII text stay in one entry; it is never split at commas. Type `\n` for a line break inside an entry (the leader prompt still flattens line breaks to spaces) and `\\` for a literal backslash. Edit an entry with **Enter**, remove it with **u**.
- Guidance from the global, project and repo layers is combined in that order with duplicates dropped, at most 50 entries in all and 1,000 characters per entry. A violation is reported on the setting when you check or save, and the save is withheld.
- Removing the project's last guidance entry stores an empty list, which adds nothing and does not hide global guidance. Press **u** on the `guidance` header to remove the project's list entirely.

Nothing is written until you save the whole project draft from **Review and save**. See [Editing project settings in the TUI](07-configuration.md#editing-project-settings-in-the-tui) for all controls.

### Global and repo settings

Both the global config and repo config can set `workflows.dynamic`. For `agentsToModels`, a repo map replaces the global map. If the repo map is `{}`, it falls through to the global map; a repo that wants Dockerfile discovery must set an explicit non-empty map of its own agents. A global map can list agents for many projects: entries whose agent has no Dockerfile in the current repo are skipped with a warning. If every global entry is skipped, awman falls back to Dockerfile discovery.

Guidance from the global and repo lists is combined in that order, with duplicate entries dropped. The combined list can contain at most 50 entries. The repo can add project-specific instructions while inheriting the global guidance.

The scalar keys `defaultLeader` and `workflows.maxConcurrentSteps` use the repo value when set, then the global value. A repo `defaultLeader` takes precedence over a global one, which is why leader resolution checks the global setting after repo config.

---

## The leader step

The leader agent runs like a regular workflow step:

- **Stuck detection** fires after 30 seconds of inactivity
- **60-second yolo countdown** starts automatically (dynamic mode always enforces `--yolo`)
- **Auto-advance** kills the container when the countdown expires and reads the generated file
- **`n`** (CLI, `[n] advance now`) or `→` (WCB) advances immediately without waiting for the countdown; **`c`** (CLI, `[c] cancel the countdown`) or Esc (TUI) cancels it
- **Ctrl+W** opens the Workflow Control Board at any time

In the Workflow Control Board, the right-arrow action is labelled **"Start dynamic workflow"** instead of the usual "Next: new container", reflecting that advancing past the leader step starts the generated workflow.

In the TUI, the moment the leader container is killed (or exits on its own), its container window closes and the [summary bar](02-using-the-tui.md#when-the-container-exits) takes its place, so the execution window stays visible while awman validates the generated file and launches the workflow.

Other WCB actions work identically to a regular step:

| Action | Effect |
|--------|--------|
| **↑ Restart** | Kill the leader container, delete the current `workflow.toml`, and re-launch a fresh leader with the same prompt |
| **→ Start dynamic workflow** | Kill the leader container and proceed to validate and execute the generated file |
| **Ctrl+C / [a] Abort** | Kill the leader container and abort the entire dynamic run — no workflow is executed |
| **[p] Pause** | Kill the leader container and pause; you can resume later |
| **Esc Dismiss** | Close the WCB without affecting the running leader |

---

## Repair loop

If the leader exits with a nonzero code before writing `workflow.toml`, awman reports a leader failure with that exit code and does not start a repair agent. Otherwise, if the leader's `workflow.toml` is missing, fails to parse, references agents the project does not have, or would be refused before it starts (for example a mode a step's agent cannot deliver, a settings profile a step's agent cannot use, parallel steps sharing a settings profile, or, in a named project, a `repo` selector, context scope or overlay the project does not allow), awman does not abort immediately. Instead, it launches a **repair agent**, using the leader's agent and model, with a prompt that includes the exact validation error and the workflow format documentation.

The repair loop runs up to **3 times** before giving up:

```
Attempt 1: leader writes workflow.toml → validate → error found
Attempt 1 repair: repair agent fixes the file → re-validate → passes → proceed
```

```
Attempt 1: leader writes nothing → validate → missing-file error
Attempt 1 repair: repair agent writes a file → validate → bad agent name
Attempt 2 repair: repair agent fixes agent name → validate → passes → proceed
```

If all 3 repair attempts fail, awman surfaces the final error and the path to the last generated file so you can inspect it manually:

```
leader agent failed to produce a valid workflow.toml after 3 repair attempts; last error: workflow.toml references agents with no Dockerfile in the project:
  - "cursor" (expected .awman/Dockerfile.cursor)
Available agents: claude, codex; file is at /home/user/.awman/context/workflows/<run-id>/workflow.toml
```

Each repair agent runs through the same stuck detection → yolo countdown → auto-advance pipeline as the original leader.

---

## Resuming a failed dynamic run

A dynamic run designs its workflow once, so losing that design to a failed step would mean paying for a second leader pass. It doesn't: once the leader's `workflow.toml` validates, awman saves a copy inside the run's worktree, beside the engine's state file:

```
<worktree>/.awman/workflows/dynamic-0042.toml     the generated workflow
<worktree>/.awman/workflows/<hash>-0042-<name>.json   step-by-step progress
```

Both are gitignored, and both are deleted along with the worktree — so a run is resumable exactly as long as its worktree is.

If you cancel a failed workflow with **Ctrl+C** (see [when a step fails](05-workflows.md#when-a-step-fails)) and choose **Keep worktree** at the post-workflow prompt, re-running the same command picks up where you left off:

```
awman exec workflow --dynamic --work-item 42
```

```
╭──── Resume previous dynamic workflow? ─────────────────────╮
│ A previous dynamic run left resumable state on disk.       │
│                                                            │
│ Work item: 0042                                            │
│ Worktree: awman-0042-tend-the-orchard                      │
│ Progress: 2/5 step(s) completed.                           │
│                                                            │
│ Resume it from one of these steps, or start over?          │
│                                                            │
│  [1] Resume from 'implement' (the step that failed)        │
│  [2] Resume from 'design' (the step before it)             │
│  [3] Resume from 'review' (the step after it)              │
│  [f] Start a fresh dynamic workflow                        │
│  [q] Cancel — leave the saved run alone and do nothing     │
│                                                            │
│  [Esc] Cancel — leave the saved run alone and do nothing   │
╰────────────────────────────────────────────────────────────╯
```

This is the same prompt a plain `exec workflow` shows when it finds saved state — see [Resuming](05-workflows.md#resuming). The three offered start points are named after the real steps in the saved workflow: the one that failed, its predecessor, and its successor. Picking one reruns that step and its direct and indirect dependents. Completed or skipped steps on other branches keep their status and do not run again. Unfinished prerequisites of the chosen step are marked skipped; unfinished work on other branches remains eligible to run. Accepting a dynamic resume also skips the leader-design pass entirely, so a resume costs no leader tokens at all.

For interactive hosts, accepting a resume also answers the [existing-worktree question](05-workflows.md#worktrees), so awman reuses that checkout without a second dialog. An explicit `--on-existing-worktree` policy takes precedence: `recreate` discards the saved workflow and state and runs a fresh leader pass; `fail` stops before any resume prompt or state change. The API defaults to `fail` even when saved dynamic state exists, so API clients must select `resume` explicitly. Squad and piped CLI continue to default to `resume`.

Choosing **`f`** deletes the saved workflow *and* its state, then designs a new workflow as usual — a leader pass you have already paid for is gone for good, so it is the one answer you have to type. The worktree itself is left alone; you are asked separately whether to reuse or recreate it (or answer in advance with `--on-existing-worktree`).

Pressing **Esc cancels the command**. Nothing is designed, nothing is deleted, no worktree is touched, and the same offer is waiting the next time you run it. The prompt is raised before the worktree is prepared and before any leader launches, so there is nothing to undo.

If the worktree is still there but a previous run cannot be reconstructed, awman says exactly what is missing and waits for you to press Enter before designing a fresh workflow:

```
╭──── Cannot resume previous workflow ───────────────────────╮
│ The worktree for work item 0042 is still on disk, but the  │
│ previous dynamic workflow cannot be resumed:               │
│                                                            │
│ no saved workflow.toml at <path> — the previous run's      │
│ generated workflow is gone                                 │
│                                                            │
│ A fresh dynamic workflow will be designed instead.         │
│                                                            │
│  [c] Continue — start a fresh dynamic workflow             │
╰────────────────────────────────────────────────────────────╯
```

This notice only appears when a run really did leave half of itself behind. A worktree with no previous run in it, or one kept after a run that finished, is simply a fresh start — you are not told that a successful run "cannot be resumed".

A dynamic run that finishes cleanly deletes both its saved workflow and its state, so the next run on that work item always starts from a fresh design — whether it finished on its first attempt or on a resume.

[`awman clean`](13-cleaning-up.md) keeps the worktree, context directory and saved state of a run that can still be resumed.

---

## Flag rules

| Rule | Error |
|------|-------|
| `--dynamic` with a positional workflow path | `cannot specify a workflow file path with --dynamic; the path is created automatically` |
| `--dynamic` without `--work-item` | `--dynamic requires --work-item` |
| `--leader` without `--dynamic` | `--leader is only valid with --dynamic` |
| `--dynamic --plan` | `--dynamic cannot be used with --plan because dynamic mode enforces --yolo` |
| Malformed `--leader` value | `expected agent::model (e.g. claude::claude-opus-4-8), got "<value>"` |

Each is reported as an invalid value for the named flag and exits with code 2 (invalid usage), before any container work begins.

---

## Flags

| Flag | Description |
|------|-------------|
| `--dynamic` | Enable dynamic mode — the leader agent designs the workflow file |
| `--work-item <REF>` | Required with `--dynamic`; the reference to the work item to pass to the leader |
| `--leader <agent::model>` | Override the agent container and model used for the leader step |
| `--model <NAME>` | Default model for the generated workflow's steps; also the leader's model when neither `--leader` nor `defaultLeader` is set |
| `--agent-flag=<ARG>` | Extra argument for the selected agent (`--agent`, else config): the leader when it runs that agent, and generated steps that use the workflow's default agent. Other agents keep their configured [`agents.flags`](07-configuration.md#pass-extra-flags-to-an-agent) |

The leader and every generated step also get their agent's configured `agents.flags`. These are read from the repository you launched from, not the worktree, so an `agents.flags` entry you haven't committed still reaches the leader.

Dynamic mode always enforces `--yolo`, `--worktree`, and `--overlay context(workflow)`. Passing any of these explicitly has no effect (they are already active).

---

## Edge cases

| Situation | Behaviour |
|-----------|-----------|
| Work item file not found or unreadable | Hard error before any container work; the file is required for the leader prompt |
| Leader exits with a nonzero code without writing `workflow.toml` | Leader failure reported with its exit code; repair loop is not entered |
| awman cannot wait on the leader container (the runtime wait fails) | Leader failure reported with the reason; repair loop is not entered |
| Leader exits cleanly (or is stopped by the countdown) without writing `workflow.toml` | Repair loop: missing-file error passed to repair agent |
| Leader writes invalid TOML | Repair loop: parse error passed to repair agent |
| Leader references an unknown agent | Repair loop: agent validation error lists unknown agents and available ones |
| Repair agent exhausts 3 attempts | Final error surfaced with the file path for manual inspection |
| Repair agent deletes the file instead of fixing it | Treated as missing-file error on next validation pass; repair loop continues |
| Leader references a valid agent with no built image | Image is built automatically before the workflow starts (not a repair-loop error) |
| Agent image build fails | Hard error with build output; workflow does not start; repair loop is not entered |
| `aw` is the leader or an offered agent, and it has no manifest or an unapproved one that nobody can review | Refused before any image is built |
| `agents.launchMode` is `acp` and the leader or an offered agent supports ACP | Refused before the leader runs; see [Workflows and unsupported agents](03-agent-sessions.md#workflows-and-unsupported-agents) |
| Runtime cannot build the protected Git layout | Refused before the worktree is created |
| Leader modifies source files outside the context directory | Dynamic run aborts before executing the generated workflow; changed paths are reported |
| User restarts the leader via WCB | Current leader container killed, `workflow.toml` deleted, fresh leader launched |
| Esc during the leader yolo countdown | Countdown cancelled; leader stays running for further interaction |
| User aborts from the leader control board | Leader container killed, entire dynamic run aborts — no workflow executes |
| User pauses during the leader step | Leader container killed; resume semantics follow the standard workflow pause/resume path |
| A generated workflow step fails | The [step-failure control board](05-workflows.md#when-a-step-fails) opens: restart, go back, skip ahead, pause, or Ctrl+C to cancel |
| Re-run after cancelling a failed run, worktree kept | Resume prompt offers the failed step, the one before it, and the one after it, by name |
| Re-run after cancelling, worktree discarded | Nothing to find; a fresh leader designs a new workflow |
| Worktree kept but `.awman/workflows` cleaned out | The reason is shown, and a fresh dynamic workflow starts once you press Enter |
| Esc at the resume prompt | The command cancels: no leader, no worktree change, and the saved run is left exactly as it was |
| Worktree kept after a run that finished | Both halves were already deleted; a fresh workflow is designed with no notice |
| Previous run completed every step but its state survived | Nothing to resume; you are told so, and a fresh workflow is designed |
| Leader becomes unstuck during yolo countdown | Countdown cancelled; leader continues running normally |
| `--leader` and `--model` both set | `--leader` controls the leader's agent and model; `--model` applies to the generated workflow's steps |
| Context directory already contains a `workflow.toml` from a previous run | Deleted before the leader launches; stale files are never executed |
| `workflows.dynamic.agentsToModels` references a repo agent with no matching Dockerfile | Hard error before any container is spawned; global agents without a Dockerfile in this repo are skipped with a warning |
| Repo `workflows.dynamic.agentsToModels` is `{}` (empty map) | Falls through to the global map; set an explicit repo map to use only this repo's Dockerfile discovery |
| `workflows.dynamic.agentsToModels` key matches a Dockerfile only after case folding | Workflow proceeds using the lowercase agent name; a warning is shown |
| Two `workflows.dynamic.agentsToModels` keys fold to the same agent (e.g. `"Claude"` and `"claude"`) | Error at workflow start, before any container is spawned; ambiguous model lists are never merged |
| `workflows.maxConcurrentSteps` is `0` | Rejected when the config is loaded — awman never starts with this value |
| `workflows.dynamic.defaultLeader` is malformed | Rejected when the config is loaded, before any UI or workflow starts |
| `--leader` and `workflows.dynamic.defaultLeader` both set | `--leader` wins |
| `--model` and `workflows.dynamic.defaultLeader` both set, no `--leader` | `defaultLeader` controls the leader's model; `--model` still applies to the generated workflow's steps |
| Global and repo `workflows.dynamic.guidance` both set | Lists concatenate global first, repo second, with duplicates dropped; the combined list is limited to 50 entries |
| Both `workflows.dynamic.guidance` lists are empty | No guidance block is injected into the leader prompt |
| A `workflows.dynamic.guidance` entry exceeds 1,000 characters | Rejected when the config is loaded |
| A `workflows.dynamic.guidance` entry is empty or whitespace-only | Rejected when the config is loaded |

---

[← Workflows](05-workflows.md) · [Next: Configuration →](07-configuration.md)
