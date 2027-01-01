# squad

Your squad is a group of agents that work on your behalf while you're doing
something else. You give the squad tasks — "when a new issue is opened, triage
it and post a plan" — and it watches for each one and runs a workflow when it
fires.

Your squad lives inside `awman`: there's no separate program to install or run,
and you direct it from the same CLI and TUI as everything else.

---

## When to build a squad

Give your squad the routine, repeatable work you'd otherwise have to trigger by
hand every time it comes up:

- Triaging new issues as they're opened
- Reacting to a comment or label on a GitHub issue or PR
- Watching for failing tests on open PRs and pushing a fix
- Any other "when X happens in my repo, do Y" rule you want handled without
  babysitting it

For a single task you want to do right now yourself, use `awman chat` or
`awman exec prompt` instead — see [Agent Sessions](03-agent-sessions.md) and
[API mode](09-api-and-remote-mode.md#one-shot-scripted-execution-exec).

---

## Tasks

A **task** is a job you hand your squad: an "if... then..." rule saying what to
watch for and what you want done when it fires. Some examples:

- "Whenever a new issue is opened in the awman repo, analyze it, draft a
  plan, and comment the plan on the issue."
- "Whenever I comment `/squad` on an issue, research the comment and post a
  followup with findings and/or an updated plan."
- "When the `ready-to-implement` label is added to an issue, implement the
  approved plan and open a PR."
- "If any open PR has failing tests, check out the branch, fix the failure,
  and push the fix."

On a regular interval (6 hours by default, configurable per task), your squad
puts a **task-evaluation agent** on the task, with access to the task's durable
workspace at `~/.awman/squad/tasks/<name>/workspace/`. That agent decides whether
the task is currently met and, if so, writes or reuses a workflow file describing
what to do. The squad then validates that workflow and runs it unattended, the
same way `awman exec workflow --dynamic` would.

Every task captures its effective workspace and mount scope at creation time.
The effective workspace may be the durable default workspace or a custom
folder/repository; see [Task workspaces](#task-workspaces) and [Guardrails for
unattended execution](#guardrails-for-unattended-execution) below.

---

## Giving your squad a task

### From the CLI

```sh
awman squad add \
  --name issue-triage \
  --description "Whenever a new issue is opened, analyze it and post a plan as a comment." \
  --workspace default \
  --interval 10m \
  --mount-scope gitroot
```

The interactive interview also asks which workflow prerequisites (commit
identity, SSH key, GitHub token) the task may use; on the command line, set them
with the `--prerequisite-*` flags. For repository-backed tasks, these grants
let workflow Git/PR steps use credentials without broad task overlays.

What the interview asks depends on the task's workspace. A task whose
workspace is a plain directory — the default workspace, or a custom folder that
is not a Git repository root, including a subdirectory inside a repository —
has no Git remote to push to, so it is never asked about, checked for, or
warned about a Git remote, upstream, push access (SSH key or GitHub token), a
pushed branch, or pull requests. The only question it can get is the optional
commit identity, and declining or leaving it unset produces no warning. An
identity chosen in the interview is passed only to containers running
`commit_changes`. A fixed identity set through explicit flags still applies to
every workflow container. Directory task
leaders and runs omit the Git/PR checks described above. If a directory task's workflow clones a repository and
pushes or opens a pull request, supply the SSH key or GitHub token through
explicit task overlays (for example `ssh()` or `env(GITHUB_TOKEN)`; see
[Overlays](08-overlays.md)). `ssh()` uses the home directory captured for the
task session, and `env()` reads that session's explicit environment. Without
them, such a step runs and fails visibly as a step rather than being blocked
beforehand. A task whose workspace is a Git
repository root keeps the full set of checks described above.

Task policies are layered over the global former squad prerequisite setting
defaults: a task that changes only its SSH policy still inherits the global
token sources. Requests that arrive through the squad daemon's HTTP routes obey
the same global `workflows.prerequisites.allowApiClientGrants` ceiling as API
requests, and those decisions are rechecked when the task runs. A task
workspace's `config.json` cannot define trusted prerequisite host commands.

| Flag | Description |
|------|-------------|
| `--name <slug>` | Required. The task's identifier — lowercase letters, digits, and hyphens only (no leading/trailing hyphen), used to name its data directory and its containers. |
| `--description <text>` | Required. The natural-language "if... then..." rule the evaluation agent reads every tick. |
| `--workspace <default\|path>` | Bind the task to its durable default workspace, or to an existing custom folder/repository. If omitted, the default workspace is used. `--repo <path>` remains a legacy synonym for a custom workspace. |
| `--overlay <spec>` | Add a `dir()`, `ssh()`, `env()`, or `skill()` overlay to every container for this task. Repeat the flag for multiple overlays; malformed syntax is rejected when the task is created. See [Overlays](08-overlays.md). |
| `--interval <duration>` | How often the task is evaluated (default `6h`). |
| `--agent <name>` / `--model <name>` | Override the agent/model used for this task's evaluations, taking priority over the global squad settings (`workflows.dynamic.*`) (see [Configuring squad](#configuring-squad) below). |
| `--agent-models <agent>=<model>[,<model>…]` | Give this task its own pool of agents and models, written to its `config.json`. Repeat the flag for more agents. See [Choosing a task's agents and models](#choosing-a-tasks-agents-and-models). |
| `--mount-scope <cwd\|gitroot>` | Only meaningful for a custom workspace that is a Git repository root, where both values name that same root (default `gitroot`). Captured once and never changed later. Every other workspace — the default durable workspace, a plain directory, or a subdirectory of a repository — is mounted directly, as given. |
| `--prerequisite-identity <value>` | Set the task's commit identity policy: `host`, `deny`, or `Name <email>`. |
| `--prerequisite-ssh <value>` | Set the SSH policy: a key path, `all`, or `deny`. `all` allows the whole SSH directory to be mounted for steps that need SSH. |
| `--prerequisite-token <value>` | Set the GitHub token policy: `env:NAME`, `acquire` or `deny`. The daemon resolves an allowed source when a workflow needs it. |
| `--prerequisite-unresolved <warn\|fail>` | Decide whether an unattended run continues with unresolved workflow requirements or fails before workflow execution. |
| `--interview` | Collect the task fields through the interactive interview, including the multiline description, workspace choice, and overlays. Needs a terminal: through a pipe, each question fails with "interactive input unavailable" rather than choosing an answer for you. |
| `-n, --headless` | Never prompt: refuse anything that would need a confirmation instead of asking. Cannot be combined with `--interview`. |

Task names are lowercase slugs: letters `a`–`z`, digits `0`–`9`, and
hyphens, starting and ending with a letter or digit. A name with uppercase
letters, underscores, spaces, or a leading or trailing hyphen is rejected
before the task is created.

Once created, manage it with the rest of the CRUD subcommands:

```sh
awman squad list                   # table of every task
awman squad show issue-triage      # description, schedule, and run history (with verdict reasons)
awman squad edit issue-triage      # change it — see below
awman squad trigger issue-triage   # evaluate it now, ignoring its schedule
awman squad cancel issue-triage    # stop the run in progress
awman squad pause issue-triage     # stop evaluating it without deleting it
awman squad resume issue-triage
awman squad remove issue-triage    # delete it
```

Add `--json` to `list`/`show`/`status` for machine-readable output
(`--json` implies non-interactive mode).

### Editing a task

`awman squad edit <name>` (or a full task ID) changes an existing task in place, keeping its durable
workspace and its run history — unlike deleting and recreating it, which throws
both away.

```sh
awman squad edit issue-triage \
  --description "Whenever an issue is opened or reopened, analyze it and post a plan." \
  --interval 30m \
  --agent claude --model claude-opus-4-8
```

| Flag | Description |
|------|-------------|
| `--description <text>` | Replace the task's "if… then…" rule. |
| `--interval <duration>` | Replace the evaluation interval. Held to the same 60s–24h bounds `squad add` applies. |
| `--agent <name>` / `--model <name>` | Replace the task's own leader agent/model. |
| `--clear-agent` / `--clear-model` | Drop the task's own agent/model so it falls back to the squad defaults. |
| `--overlay <spec>` | Replace the task's overlay list. Repeat the flag for several; the given set replaces the stored one rather than adding to it. |
| `--clear-overlays` | Remove every overlay from the task. |
| `--agent-models <agent>=<model>[,<model>…]` | Replace the task's agent pool. Repeat the flag for more agents. |
| `--clear-agent-models` | Remove the task's own agent pool, so it inherits the global squad settings again. |
| `--prerequisite-identity <value>` / `--prerequisite-ssh <value>` / `--prerequisite-token <value>` / `--prerequisite-unresolved <warn\|fail>` | Change the task's workflow prerequisite policy. Each credential flag changes only that credential's task policy. |
| `--interview` | Collect the fields interactively, each prefilled with the task's current value. |
| `-n, --headless` | Never prompt. Cannot be combined with `--interview`. |

**A task's name, workspace, and mount scope cannot be edited.** They are captured
once when the task is created and define its identity, its data directory, its
container names, and whether its runs are worktree-isolated — see [Guardrails for
unattended execution](#guardrails-for-unattended-execution). Changing any of them
means creating a new task.

An edit with no field flags and no `--interview` is refused rather than reported
as a successful no-op.

### Triggering a task now

A task normally waits for its interval to elapse. `awman squad trigger <name>`
puts your squad on it at the next tick instead, whatever the interval says and
whatever backoff an earlier failure left outstanding:

```sh
awman squad trigger issue-triage
# Triggered task issue-triage; it will be evaluated on the next scheduler tick.
```

Your squad checks its tasks every 30 seconds, so a trigger takes effect within
half a minute — it does not start an evaluation the instant the command returns.

Triggering changes nothing about the task. Its interval, agent, model,
overlays, and last-run timestamp are all untouched, and the trigger is consumed
by the one evaluation it asks for: afterwards the task is back on its ordinary
schedule. That is the difference between `trigger` and shortening the interval
with [`squad edit`](#editing-a-task) — use `trigger` for "run this once, now",
and `edit` to change how often the task runs from here on.

Two things a trigger deliberately does not override:

- **A paused task is refused**, with a message naming `squad resume`. Pausing
  tells your squad to leave the task alone, which is not a schedule, and
  silently accepting a trigger the squad would then ignore would leave you
  watching a task you triggered do nothing.
- **A task your squad is already working on** is not picked up a second time in
  parallel. The trigger stays pending and is honoured once that run finishes.

While a trigger is pending, the task's card in the TUI reads
`Next: triggered — next tick`, and `squad show --json` reports a
`trigger_requested_at` timestamp.

In the TUI, **t** triggers the selected task from the card grid, and from
inside a task's detail modal, after a `[y]es / [n]o` confirmation.

### Canceling a run in progress

`awman squad cancel <name>` stops the run a task is executing right now —
whether its leader is still deciding or its generated workflow is already
running:

```sh
awman squad cancel issue-triage
# Canceled the in-progress run of task issue-triage; its containers are being stopped.
```

The run is recorded as `canceled` in the task's
[run history](#run-history) straight away, and every agent container the run
started — the evaluation leader and any workflow steps — is stopped, which
takes a few seconds per container. A cancel is your decision, not a failure, so
it never backs the task off: the task keeps its schedule and is evaluated again
when it is next due. A task with no run in progress is refused with a message
saying so.

In the TUI, **c** cancels the selected task's run from the card grid, and from
inside a task's detail modal, after a `[y]es / [n]o` confirmation.

### Choosing a task's agents and models

By default a task uses whatever agents and models the global
`workflows.dynamic.agentsToModels` setting allows. A task can instead carry its own pool, stored in its own config file:

```text
<AWMAN_HOME>/squad/tasks/<name>/config.json
```

That file has the same shape as every other awman config file, and holds
task-scope keys only (see [Configuration](07-configuration.md#per-task-squad-settings)):

```json
{
  "workflows": {
    "dynamic": {
      "agentsToModels": {
        "claude": ["claude-opus-4-8", "claude-sonnet-4-6"],
        "codex": ["gpt-5"]
      }
    }
  }
}
```

Set it from the command line with `--agent-models` on `squad add` or
`squad edit`:

```sh
awman squad add --name issue-triage --description "…" \
  --agent-models 'claude=claude-opus-4-8,claude-sonnet-4-6' \
  --agent-models 'codex=gpt-5'
```

…or answer the questions in the command-line interview, which asks:

1. **Whether to use the global squad settings** — only when the global config defines squad agents and models.
   Answering yes writes no task config and the task inherits those
   settings, exactly as tasks did before per-task configs existed.
2. **Extra models for the leader agent** — one at a time, blank to finish.
3. **Extra agents this task may use**, each followed by its own models.

Answering "no more" to everything writes no file at all. In the TUI, use
the **Leader and agent pool** section of the task editor to make these choices.

A key the task file sets wins for that task. The agents, models and leader
it omits come from the `.awman/config.json` of the repository or directory the
task runs in, then the global file. `workflows.dynamic.guidance` is read from
the global file and the task file only (the task's entries add to the global
ones), so a task can narrow its agent pool while keeping the standing
`guidance` every task gets; see
[Configuration: Per-task squad settings](07-configuration.md#per-task-squad-settings).
To change a setting for one task, write it to the task's file, which always
wins for that task:

```sh
awman config set workflows.dynamic.defaultLeader claude::claude-opus-4-8 --task issue-triage
```

The leader is the task's own agent, else the effective
`workflows.dynamic.defaultLeader`, else your default agent (`agents.default`).
Its model is the task's own, else the default leader's, else the first model
the pool lists for that agent (again regardless of case). A `defaultLeader`
that is not `agent::model` fails the run naming the file (or environment
variable) it came from and the command that fixes it for the task,
`awman config set workflows.dynamic.defaultLeader <agent::model> --task <task>`;
a task with no leader at all fails naming `awman squad edit <task>` and the
two `awman config set … --task <task>` commands that would supply one (use
`--global` instead to set it for every task). When the leader that
`defaultLeader` chose cannot run (its definition is refused, or its agent
cannot be admitted), the error says the leader is set by that key and file,
and names the `--task` and `squad edit` commands that choose another. If an image build fails while a run prepares its images, the run
fails with the build's own error and the path of its build log.

The leader is offered exactly the agents in the task's effective pool, or,
when there is no pool, every agent with a Dockerfile in the task's repository
or image context. In a repository task every agent in a pool from the task or
repository file needs its `.awman/Dockerfile.<agent>` (`awman init --agent
<agent>` creates it); an agent in the global pool with no Dockerfile in the
repository is skipped with a warning, and when the global pool lists none the
leader is offered every agent with a Dockerfile, as a dynamic workflow
does. A
directory task writes its own recipes, so its pool only needs agents awman
knows: the first run with a pool prepares every pool agent, and a recipe in
the task context that the pool does not list is neither offered nor built.
For both scheduled and manually triggered runs, Squad checks the host login
for agents using managed Claude OAuth. If Squad cannot read the leader's
credential, the run fails before building images. If Claude is an optional
agent, Squad warns and leaves it out of the choices for this run.
An explicit `ANTHROPIC_API_KEY` or `CLAUDE_CODE_OAUTH_TOKEN` supplied through
an environment overlay takes precedence. You manage its renewal.

When the leader's token is close to expiry, Squad waits up to 30 seconds
for live refresh before sending the task. If the token is still expired,
check the error in `awman squad show <name>`, restore the host login, run
`awman ready --agent claude`, then retry with `awman squad trigger <name>`.
The [refresh settings](07-configuration.md#control-credential-refresh-agentsauthrefresh)
come from the daemon's global configuration.

Every offered agent is prepared before the leader launches, so it can choose
one for a workflow step without pausing later for image setup. The generated
workflow's images are made ready once per run, so a failed rebuild is
attempted and reported once.
On Docker and Apple Containers, fresh images are reused; stale or unlabelled
images are rebuilt, and missing images are built. If a refresh of an existing
image fails, the run keeps that image and records a stale-image warning. The
warning is marked in run history and explained in the run detail. On importing
runtimes, images are acquired from the configured source. With builtin's
builder enabled and a local `apple-local` or `docker-local` source, squad
builds missing or stale images in that store before importing them.

Squad can use every built-in agent as leader or in the pool, including Cursor, OpenCode 2 and [aw](03-agent-sessions.md#aw-agent-wasm). For aw, the machine that runs the daemon needs a [manifest](03-agent-sessions.md#set-up-aw), and the daemon needs the variables it reads. A run never asks for approval, so approve a manifest that is in the task's workspace beforehand: run `awman ready --agent aw` in a terminal, in that workspace.

Squad checks aw before it builds any image, also when aw is only in the pool. Without a manifest the run fails with `aw_setup_missing`, and with an unapproved one with `aw_manifest_untrusted`. A pool made from every agent with a Dockerfile includes aw if there is a `.awman/Dockerfile.aw`, so set an agent pool without it if you do not use aw there. If an agent changes the manifest during a run, later steps and runs need your approval again.

### Task workspaces

By default, a task uses its own durable workspace:
`~/.awman/squad/tasks/<name>/workspace/`. It is created when the task is
created and reused for every evaluation and workflow run. Files written there
survive between runs, including files left by a task whose agent stops
unexpectedly. The workspace is removed only when the task itself is removed
and you confirm deletion (or use `--yes`).

With `--workspace <path>`, the path must already exist. A path that is the
*root* of a Git repository is worktree-isolated for runs. Any other path — a
plain directory, or a subdirectory inside a repository — is mounted directly,
exactly as it was given: squad never widens a run's view from the folder you
picked to its enclosing repository. In the interactive interview, a custom
path that is not a Git repository root is kept only after a warning and
confirmation. A missing path is an error and is never created automatically.
These choices are captured when the task is created; squad does not silently
change workspace mode later.

If the custom path is a *parent* of the directory you are standing in, squad
asks you to confirm the wider mount scope first — the same confirmation every
other awman mount-scope flow applies. This holds whether you answered the
interview or passed `--workspace` on the command line; with `-n` the widening
is refused outright instead of being asked about.

A directory task uses a task-owned image context at
`~/.awman/squad/tasks/<name>/workspace/`. This is the default task workspace
itself, or, for a custom non-Git directory, the directory mounted in the
container as `/awman/context/workflow`. Squad creates `Dockerfile.dev` and
`.awman/Dockerfile.<agent>` there from its bundled templates when they are
missing; existing recipe files are kept and can be edited in that directory.
The custom directory remains mounted at `/workspace`, but squad does not write
recipes there or use it as the image build context.

For a custom non-Git task, squad checks the old recipe locations in the custom
directory once and copies safe, needed recipes and their local build inputs
into the task-owned context when those destinations are absent. If a task-owned
file already exists, it takes precedence and squad warns that the legacy file
is no longer used. Unsupported or unsafe legacy `COPY` inputs stop preparation
with guidance to move the recipe and its inputs into the task context. After
this one-time migration, edits to legacy recipes in the custom directory have
no effect. The migration checks recipes needed on its first run; if you add an
agent later, create or copy its recipe into the task context. The new per-task
image tags mean the first run after upgrading a custom non-Git task prepares its
images again: Docker and Apple Containers build them, while builtin acquires
them from its configured source. Old images are left in the runtime. Removing
the task removes its task-owned recipes with the task.

Edit recipes and their build inputs in the task context; changes take effect
when the next run prepares its images. Squad does not refresh directory-task
images again as part of that run's generated workflow, so edits made while a
run is underway apply at the following run's preparation. The task-specific
image tags are shared by runs of the same task, so another awman process using
the same task name and data can still update a tag while a run is active.
Directory-task images use task-specific tags, such as
`awman-squad-<name>:latest` and `awman-squad-<name>-<agent>:latest`. A custom
workspace that is a Git repository continues to use that repository's image
context and tags.

Older agent recipes that still name `awman-workspace:latest` as their base
use the current task's base image when built, including with builtin's local
builder. Your saved Dockerfiles are preserved; no registry copy of that old
base image is required.

Whether the task uses the default workspace or a custom path, the durable
task workspace is also available to its containers through the
`context(workflow)` location. This gives custom-workspace tasks a stable place
for task-scoped files and data. Overlay specifications configured on a task
are additive with global, repository, environment, and workflow overlays; see
[Overlays](08-overlays.md) for the syntax and merge rules.

### What the leader agent is told about them

Each run, before it designs anything, the leader agent is given the merged
overlay set as an inventory in its prompt: which host directories are mounted
and where, which skills it can call, which context directories the steps will
get, and — split into *set* and *declared but not set* — which environment
variables the task named. It also receives a summary of the task's workflow
prerequisite policy and available workflow needs. Names only, never values.

This helps the leader plan workflow steps around the credentials the task is
allowed to use. During an unattended run, the squad daemon resolves the task's
policy and host credential sources before starting the workflow, then supplies
granted credentials only to the teardown steps that need them. Secrets are not
saved in the task policy or passed to the leader. A task with no configured
prerequisite policy is warned in its run log; it cannot interactively approve
credentials while unattended.

### From the TUI

Every action available on the command line is also available as a key
binding on the Squad dashboard (see [Squad in the TUI](#squad-in-the-tui) below) —
pressing **n** to create a task, **e** to edit one, **t** to trigger one,
**p**/**r** to pause/resume, and **d** to remove all dispatch through the same
commands the CLI uses, just from the dashboard instead of a terminal prompt.

The TUI opens a sectioned task editor. Use **n** on the dashboard or
**Ctrl-T** on any Squad tab for a new task; use **e** on a card or in its
detail view to edit one. You can also enter `squad add --interview` or
`squad edit <task> --interview` in an ordinary directory tab's command box.
The command-line `--interview` still asks its questions in sequence.

For a new task, **Task details** lists any missing required fields. Enter a
name and description. The interval defaults to six hours. You can leave
sections marked **[optional]** as they are. If **[confirm]** appears beside
**Workspace**, open it to confirm the folder.

Choose sections in any order and revisit them to change task details,
workspace, leader and agent pool, overlays, or workflow prerequisites. For a
new task, choose the default durable workspace or an existing custom folder or
repository. Review shows the workspace and mount scope that will be captured;
a parent directory or a path that is not a Git repository root requires
confirmation before saving. If you change the path, review the new choice and
confirm it as needed.

For an existing task, name, workspace and mount scope are read-only: they
identify the task and fix its workspace and isolation at creation. Create a
new task to choose different values. The editor shows task-specific leader
agent, model and pool values separately from inherited values. Leave a field
alone to keep it, enter a value to override it, or select it and press **u**
to clear the override and use the inherited value. The agent pool is inherited
as a whole or set as the task's own list; an empty task pool returns to the
inherited pool. For a new task the displayed defaults are daemon-wide. A
custom repository workspace can supply its own inherited settings. Task
overlays can be added, edited, removed and reordered;
overlays added for every run are shown separately and are read-only.

Review the draft before saving. Problems, refused saves and connection errors
leave the draft available to correct or retry. If the task definition changed
elsewhere, the editor keeps your draft and prevents a silent overwrite. Press
**r** to review your draft against the latest definition before saving. If the
task was deleted, it cannot be saved or recreated from that editor. Pause,
resume, trigger and run activity alone do not cause an edit conflict. If a
save's result is unknown, the editor checks its outcome; press **r** to check
again when offered. If the creation command itself ends before the outcome
is known, the draft is kept for reference. Check the dashboard for the task
before creating another one. A saved edit applies to future runs; a run already in
progress continues with its original settings.

See [Creating and editing Squad tasks](02-using-the-tui.md#creating-and-editing-squad-tasks)
for navigation, review, save and discard keys.

---

## Task environment values

A task's `env(VAR)` overlay (see [Overlays](08-overlays.md#overlay-types)) names a
host environment variable the squad daemon must hand to that task's
containers. Squad tracks, for every such name across every task, whether it
currently holds a value, and warns you when it doesn't.

Coverage includes overlays from the task's flags, its workspace and task
configuration files, global configuration, and `AWMAN_OVERLAYS`. Comma-separated
overlay lists are supported. Configuration edits appear on the next coverage
refresh; missing names are shown on task cards and in task details.

### How the daemon gets its environment

The squad daemon is a long-lived background process — often started once, at
login or the first time any `awman squad` command needed it, and left running
for days. Like any other process, it doesn't see a variable you `export` in a
shell afterward; nothing does, short of restarting it.

Instead, any `awman squad` command that needs a working daemon — `add`,
`edit`, `list`, `show`, `trigger`, `pause`/`resume`, `remove`, `attach`, and
`squad env` itself, as well as selecting Squad in the TUI — first compares what the
daemon already holds against what your current shell can see, and pushes
anything new or different before doing its own work. Nothing is ever re-sent
once the daemon already has it: both sides compare a digest, never the value
itself (a salted per-name hash served over the daemon's authenticated local
socket), so once your shell is caught up this costs nothing and no secret
crosses the wire. Exporting a variable and then running *any* squad command —
not just `awman squad env --push` — is enough for the daemon to pick it up.

The one exception is `awman daemon status`: it's a lightweight liveness probe
and deliberately pushes nothing, so checking status never has the side effect
of arming a task.

### The "daemon has no value for" warning

`squad add` and `squad edit` print this once, right after creating or
updating a task, if the task you just defined declares an `env()` name the
daemon doesn't currently have a value for:

```
⚠ Task "nightly-triage" was created, but the squad daemon has no value for ANTHROPIC_KEY.

  Its containers will start without it until it is supplied. To fix:
      read -rs ANTHROPIC_KEY && export ANTHROPIC_KEY      # in any shell; keeps it out of shell history
      awman squad env --push       # or just run any awman squad command

  Check state at any time with `awman squad env`.
Created task nightly-triage.
```

It's a warning, not a rejection — the task above **is** created, and the same
warning fires (with "updated" in place of "created") from `squad edit`. The
task's containers simply start without that variable until one is supplied.
Every `env()` name is treated the same way — there are no exempt names.

The leader agent is told the same thing each run: a name the daemon still has
no value for is listed in its prompt as declared but not set, so it plans
around the gap instead of writing a workflow that dies on it, and can name what
was missing in the run's verdict reason.

To clear it, export the missing variable in any shell and run any
`awman squad` command — or run `awman squad env --push` if you want to be
sure the push happens right away, rather than waiting for the next command
you'd run anyway.

### `awman squad env`

Reports every `env()` name the daemon needs, across every task, the daemon's
own config, and `AWMAN_OVERLAYS`: whether it currently has a value, where that
value came from, and how long a missing one has been missing. It starts the
daemon if one isn't already running, the same as `squad list`.

```sh
awman squad env
```

```
Daemon env coverage (persistence: keychain)

  NAME           STATE    SOURCE      SINCE
  ANTHROPIC_KEY  ✓ set    this shell  —
  AWS_PROFILE    ⚠ unmet  —           just now

  AWS_PROFILE is required by task "deploy-preview".
  Export it and run `awman squad env --push`.
```

No value is ever printed — only whether one is present, and, when one is,
which of `this shell`, `pushed` (an earlier push, from this or another
shell), or `keychain` (loaded from persisted storage at daemon startup) it
came from. The trailing "is required by" block lists every unmet name and the
task(s) that need it, and is omitted entirely once nothing is unmet.

| Flag | Description |
|------|-------------|
| `--push` | Push every required value your current shell has, whether or not the daemon already matches it — the flag to reach for right after rotating a token. |
| `--clear` | Remove whatever the daemon has persisted to the OS keychain. Leaves the running daemon's in-memory values untouched — see [Persisting values across a restart](#persisting-values-across-a-restart) below. |
| `--json` | Machine-readable output, same envelope as `list`/`show`/`status`. |

In `--json` output, each row's `state` is `"set"` or `"unmet"` (the wire form
of the `✓`/`⚠` glyphs above), and the header's `persistence` field is the
`--clear`/keychain state described below. If no daemon could be reached to
answer at all, `persistence` is omitted from the JSON entirely rather than
sent as `""` — the two are not the same thing: `""` would mean "asked, got
nothing back," where an absent field means "couldn't ask."

`--push` re-sends every required name your shell has and re-reads the table,
so a row you just fixed shows the update immediately:

```sh
AWS_PROFILE=preview awman squad env --push
```

```
Daemon env coverage (persistence: keychain)

  NAME           STATE   SOURCE      SINCE
  ANTHROPIC_KEY  ✓ set   pushed      —
  AWS_PROFILE    ✓ set   this shell  —
```

`--clear` removes the persisted keychain item and says so as a second line
between the header and the table, but leaves every row's `STATE` exactly as
it was — clearing what's *stored* must not disarm a daemon that's running
fine:

```sh
awman squad env --clear
```

```
Daemon env coverage (persistence: keychain)

  Stored env item removed. The running daemon keeps the values it already holds.

  NAME           STATE   SOURCE  SINCE
  ANTHROPIC_KEY  ✓ set   pushed  —
  AWS_PROFILE    ✓ set   pushed  —
```

If nothing was stored to begin with, that line instead reads
`No stored env item to remove (this daemon persists nothing).`

### Persisting values across a restart

By default (`daemon.features.squad.envPersistence` is `keychain` — see [Configuration: Squad
daemon configuration](07-configuration.md#squad-feature-configuration)), squad
stores the values it holds for `env()` names in the OS keychain, so a daemon
the OS restarts on your behalf — launchd at login, systemd after a crash —
comes back already armed instead of needing every task's variables pushed
again from a live shell. A pushed value always overwrites a stored one; the
keychain is only a cold-start hint, never the source of truth for a running
daemon.

Know what the keychain does and does not defend against before leaving this
on. It protects the stored values against **other users** on the machine, and
against an offline copy of the disk while the keychain is locked. It does
**not** protect them against a process running as *you*: anything under your
own account can read the item back with `security find-generic-password -s
awman-squad -a daemon-env -w` (macOS) or `secret-tool lookup service
awman-squad account daemon-env` (Linux), with no prompt. That unprompted read
is exactly what lets the daemon come back armed without asking you for
anything at login. If that trade isn't one you want on a particular machine,
set `daemon.features.squad.envPersistence` to `none` there.

Only names some task actually declares are ever requested, held, or stored.
A daemon with no tasks requires nothing, transmits nothing, and persists
nothing.

If the keychain isn't usable — `secret-tool` not installed, a locked login
keychain, no keychain backend on the platform, or a keychain call that fails
outright — the daemon falls back to persisting nothing rather than failing to
start. `awman squad env` reports this in its header as
`persistence: unavailable(<reason>)`, and `awman daemon status` appends
`; env persistence unavailable(<reason>)` to its one-line summary so you see
it without having to go looking. This isn't a failure: squad keeps
working exactly as it did before persistence existed, and every regular
`awman squad` command still resupplies the daemon as described above — the
only thing lost is a value surviving an OS-initiated restart. If you'd rather
never see the fallback and never have anything persisted, set
`daemon.features.squad.envPersistence` to `none` explicitly; an explicit `none` is never
warned about.

To remove the stored item, run `awman clean --squad-env`. It lists the item in the usual
[cleanup plan](13-cleaning-up.md#squad-environment) under "Squad daemon environment" and deletes
it only after you confirm. Plain `awman clean`, even with `--yes`, leaves it alone. This removes
only what a future restart would read back: a running daemon keeps the values it holds in memory,
but a restarted one no longer has the stored copy and needs the values pushed again.
`awman squad env --clear` removes the same item.

If you need to remove it without going through awman, the manual commands
are:

```sh
# macOS
security delete-generic-password -s awman-squad -a daemon-env

# Linux
secret-tool clear service awman-squad account daemon-env
```

---

## Squad in the TUI

Squad appears in the TUI as a **pseudo-project**: the last entry of the project
strip, always shown. It isn't bound to a working directory or repository. Selecting
it shows Squad's own tabs instead of a project's tabs, and selecting a project again
brings that project's tabs back unchanged.

### Opening it

- **Select the Squad entry.** The strip shows it as `S` when compact and `squad`
  when expanded. Press **Ctrl-P** to expand the strip, move with the arrow keys
  and press **Enter**, or click the entry with the mouse. Repeated **Ctrl-P** cycles
  through your projects and skips Squad; select it deliberately with the arrows.
- **Bare `awman squad` in a terminal.** Run `awman squad` with no subcommand in
  a TTY (and without `-n`/`--json`) and awman opens the TUI as usual, then
  selects Squad.

If the daemon isn't running, or its Squad feature needs to be enabled, selecting Squad asks first:

```
┌ Start squad daemon? ───────────────────────────────┐
│  The squad daemon is not running.                  │
│                                                    │
│  Start it in the background and enable squad?      │
│                                                    │
│  [y] start   [n / Esc] cancel                      │
└────────────────────────────────────────────────────┘
```

**y** enables squad in your global config if needed, starts the daemon in the
background and shows `Starting squad` while it waits; the TUI stays responsive.
**n** or **Esc** returns to the previous project. If the running daemon
already has Squad enabled, no question is asked. Bare
`awman squad` enables Squad and starts the daemon as needed without asking, because you named squad on
the command line.

Starting `awman` while the daemon's Squad feature is already running connects to it quietly
in the background — nothing is asked and no daemon is started. Squad restores
open task tabs with their current state and terminal history. Tasks still
building images show their progress on the dashboard.

### The dashboard and task tabs

Squad's tabs are:

1. **The dashboard** is always first. Its tab says `squad` on the border and
   `dashboard` inside, even while you create or edit a task. It cannot be
   closed. **Ctrl-C** on it shows `The Squad dashboard cannot be closed.` and
   opens the usual quit dialog (**Ctrl-C** again quits awman, **Esc** stays).
2. **One tab per task run in progress**, labelled with the task's name, in the
   order the runs started.

A task's tab opens **in the background** when the leader starts. On a first
run or after an image changes, check the dashboard for build progress while
you wait for the tab. Focus stays where it was. Open the tab
when you want to watch. It is an ordinary workflow tab — the same container
windows, workflow overview, status log, yolo countdown, Workflow Control Board
(**Ctrl-W**), dialogs, **Ctrl-M**/**Ctrl-O**/**Ctrl-S** slot cycling, scrolling and
copying as a tab running `exec workflow` (see [Workflows](05-workflows.md)). It takes
no typed commands; its command box reads `This tab runs its own workflow; it takes no
commands`.

The tabs belong to the daemon, not to one TUI. Every TUI connected to the same
daemon shows the same task tabs, and a TUI started later restores them. See
[Several TUIs at once](#several-tuis-at-once).

**Runs never wait for a person.** Squad runs are always interactive in the sense
that you can open the tab, watch the agent's terminal and step in, but a run
never stops to ask you anything. Every answer a run needs (mount scope, worktree
policy, prerequisite policy and so on) was captured when the task was created, and
anything it would otherwise ask fails the run immediately with a clear message.
The one exception is a prompt you asked for yourself, such as the Workflow Control
Board; that waits for you, up to 120 seconds.

### When a run ends

When a run finishes — completed, failed, cancelled or declined by the leader — its
tab shows a close countdown styled like the yolo countdown:

```
Closing in 30s
Run completed. This tab closes in 30s.
[Esc] Hide   [Ctrl-C] Close tab
```

The daemon keeps the 30-second clock, so every TUI shows the same seconds and the tab
closes for everyone at zero. **Esc** hides the notice in your TUI only; the tab still
closes. **Ctrl-C**, then **Ctrl-T**, closes the tab now. **Ctrl-A**/**Ctrl-D** still switch tabs while
the notice is up. The run's outcome and verdict reason stay in the task's
[run history](#run-history) on the dashboard.

### Closing a running task's tab

Closing a task's tab while its run is in progress **stops the run**, for every TUI.
It uses the same flow as closing an `exec workflow` tab. Minimize a maximized
container with **Ctrl-M**, press **Ctrl-C**, then **Ctrl-T** in the confirmation.
To cancel the workflow and let its tab show the final result, choose **y** in the
workflow-cancel confirmation. The agent containers the run started are stopped, and the
run is recorded as `canceled` in the task's history. To stop a run from the
dashboard instead, use **c**.

Quitting awman never stops a task: the daemon keeps running, and so do its runs.

### Starting a task

**Ctrl-T** on any Squad tab starts a new task, exactly like **n** on the dashboard. The
editor opens in the dashboard, which takes focus. Outside Squad, **Ctrl-T**
still opens the New Tab dialog, which no longer has a route to Squad.

### If the daemon goes away

The task tabs disappear, so none of them looks live. The dashboard keeps its
last task list marked `squad daemon not reachable`, and the status bar says why. Your own
tabs keep running and nothing fatal happens. awman reconnects in the background,
retrying after 1 second and doubling to at most 30 seconds, and restores the task tabs
when the daemon is back.

With `tui.backend` set to `builtin`, `auto` or `daemon`, Squad behaves the same; a
TUI that keeps its own projects in process connects to the daemon only for Squad.

### What the dashboard looks like

The dashboard's body is a generously spaced grid of rounded **task cards**.
The task name is the card's title; every value below it carries a grey label:

```
╭ issue-triage ───────────────────╮
│ Description                     │
│ Whenever an issue is opened or… │
│ Last run: 2026-09-02 09:00      │
│ Outcome: workflow executed      │
│ Next: 2026-09-02 15:00          │
╰─────────────────────────────────╯
```

`Outcome` is what the last run actually did (`workflow executed`,
`not triggered`, `failed`, `interrupted`, `canceled`, `running`, or `never run`), and
`Next` is the next scheduled evaluation — which reads `paused` while the task
is paused, and `triggered — next tick` while a [trigger](#triggering-a-task-now)
is waiting to be honoured. A task that declares an `env(VAR)` name the daemon
doesn't currently have a value for gets one more line, appended after `Next`:
`Env: ⚠ VARNAME unmet` (several names are comma-joined). The row is absent
whenever nothing is unmet, and it's informational only — it doesn't change
the card's colour; see [Task environment values](#task-environment-values)
above and [Card colours](#card-colours) below. The same line appears in the
task's detail modal (**Enter**) and in its [run history](#run-history) (**h**)
when a past run had an unmet name at the time it started. Cards reflow as the terminal
is resized, at most three to a row, so a card is always at least a third of the
dashboard's width and its description summary stays readable on a wide terminal. Use
the arrow keys to move in two dimensions, including across the final partially
filled row. The list refreshes automatically as the daemon reports changes. With no
tasks, the grid shows an empty-state prompt to press **n** and create one.

`Ctrl-G` (the git sidebar) is a no-op on the dashboard, since it isn't bound
to a repository.

### Key bindings in the task list

The card grid always has focus on the dashboard: the arrow keys work the
moment it opens, with no need to press **↑** first. The command box
under the grid is permanently inactive there — it reads `Use ↑ ↓ ← → and Enter to
navigate the squad dashboard · Ctrl-T new task` — and **Esc** does nothing, since
there is nothing to hand focus to. Switching to another tab returns
focus to that tab's own command box.

| Key | Action |
|-----|--------|
| **↑ / ↓ / ← / →** | Move between task cards |
| **Enter** | Open a detail modal for the selected task — description, workspace, mount scope, interval, overlays, agent/model, unmet `env()` values, and timestamps |
| **h** | Open the [run history](#run-history) for the selected task |
| **n** | Create a new task (**Ctrl-T** does the same from any Squad tab) |
| **e** | Edit the selected task in the sectioned editor |
| **t** | Trigger the selected task — evaluate it on the next tick, ignoring its schedule (asks for confirmation first) |
| **c** | [Cancel](#canceling-a-run-in-progress) the selected task's run in progress (asks for confirmation first) |
| **p** | Pause the selected task (asks for confirmation first) |
| **r** | Resume the selected task |
| **d** | Remove the selected task (opens a `[y]es / [n]o` confirmation first) |

The detail modal includes the same task-scoped action hints: **h** history,
**e** edit, **t** trigger, **c** cancel, **p** pause, **r** resume, **d**
delete, and **Esc** close. Those keys act on the task shown in the modal, even
if the underlying card list has changed. **t**, **c**, **p**, and **d** ask for
confirmation before acting, from the modal and from the card grid alike.

### Run history

A task's run history is a modal of its own, so a long task description can
never push it off the bottom of the detail modal. **h** opens it, from either
place:

- **From the card grid**, it shows the selected task's runs. **Esc** closes it
  and returns you to the grid — it does not open the detail modal.
- **From the detail modal**, it replaces that modal. **Esc** closes the history
  and puts the detail modal back, so you can page between the two with **h**
  and **Esc**.

The table lists each run's start time, outcome (`running`, `not triggered`,
`executed`, `failed`, `interrupted`, `canceled`), the reason the evaluation leader gave for
its verdict (why the task did or didn't trigger — kept even when the run later
fails or is canceled; `—` when it gave none or the
run never reached a verdict), finish time, and error, plus an `Unmet env`
column when any run in the history started with an unmet `env()` name. A long
reason or error is cut short with `…` so every column stays on screen. `awman
squad show` prints the same `Reason` column. **↑ / ↓** and **PgUp / PgDn** move
the highlighted row. A task that has never run says so instead of showing an
empty table. Like the detail modal, the history keeps refreshing from the daemon
while it is open.

During a build, look for **Building images** on the card, in task details,
and in run history and its detail view. The image name changes as each build
starts. The timer counts minutes and seconds since the run began, across all
images. Once preparation finishes, the same run shows `running` until it ends.
Reusing ready images skips the building phase. A run that continues with a
stale image has a `⚠` marker in the history. Open its detail to read the warning.

**Enter** opens the highlighted run's detail on top of the table: its start
and finish times, outcome, any unmet `env()` names, and the full reason and
error text, wrapped to fit. When the text is longer than the modal, **↑ / ↓**
and **PgUp / PgDn** scroll it. **Esc** goes back to the table with the same run
still highlighted. A run that is still in progress updates in place when it
finishes.

When a run saved a workflow, its detail also shows that workflow's historical
steps as a text DAG: setup, main steps grouped by stage, and teardown, with
dependencies and recorded outcomes. Use **↑ / ↓** or **PgUp / PgDn** to scroll
and **← / →** to pan a wide graph. A run that did not execute a workflow says
so with `Workflow: This run did not execute a workflow.` If its saved workflow
state is missing, unreadable, incompatible, or belongs to a different run, the
detail says `Workflow state is no longer available for this run` or explains
that the state could not be shown (unreadable, incompatible schema, or run
identity mismatch). A failed workflow lookup is shown as `Workflow unavailable`
with its error. These messages leave the run's reason and error visible.

If one of these actions fails — the daemon rejects it, or it cannot reach the
daemon at all — the reason is shown in red in the hint bar directly above the
command box, so a key never just appears to do nothing.

Global shortcuts (**Ctrl-T**, **Ctrl-A**, **Ctrl-D**, **Ctrl-M**, **Ctrl-O**,
**Ctrl-W**, **Ctrl-,**, **Ctrl-C**) keep their usual meaning while the task list has
focus — none of them are repurposed for squad. You can also type
`squad <subcommand> ...` into the command box of any *other* tab; the keys
above are shortcuts over the same path, not a separate one.

### Card colours

The **selected card** has a shaded background, a solid outline with a thick
left edge and a `➡` before its name. All other cards have dashed outlines.
The outline colour always shows the task's state, even when you select it.

| Colour | Meaning |
|--------|---------|
| Grey | Paused |
| Blue | A run is in progress right now |
| Cyan | The run is building or refreshing an image |
| Magenta | A [trigger](#triggering-a-task-now) is waiting for the next tick |
| Red | The most recent run failed |
| Yellow | Has never run |
| Green | Active, last run finished normally |

The first matching row wins from the top: a paused task is grey even if its
last run failed, a running task is blue even if a trigger is pending, and a
triggered task is magenta until the trigger is honoured. Every colour is also
spelled out in the card's body (`Next: paused`, `Outcome: failed`,
`Last run: —`, `Next: triggered — next tick`), so nothing depends on colour
alone. Cyan `building` is shown only while image preparation is doing a build;
when preparation reuses images, the run proceeds without that phase.

### The squad indicator

The bottom row of the TUI — the one showing `CWD:` under the command box —
always ends with `squad ●`, on every tab, whether or not Squad is
selected. The circle's colour follows the daemon connection and the dashboard's task list, refreshed as tasks change:

| Colour | Meaning |
|--------|---------|
| Grey | No squad daemon is running |
| Yellow | A daemon is running but this awman cannot get an answer from it — no bearer key for it (see [Authenticating network clients](#authenticating-network-clients)), a connection refused, a timeout, or any other error |
| Red | Reachable, and some active task's most recent run failed |
| Yellow | Reachable, nothing failed, and some task has an `env()` name the daemon doesn't currently hold a value for — see [Task environment values](#task-environment-values) |
| Blue | Reachable, and a task is executing right now |
| Green | Reachable, nothing failed, nothing running, nothing unmet |

Paused tasks retain their run history but their past failures do not turn the
indicator red. The first matching row wins from the top: an active task's failure outranks an
unmet variable, which outranks a running task. Yellow means "worth a look, not
broken" in both of its cases, which can never coincide. A keychain fallback
(see [Persisting values across a restart](#persisting-values-across-a-restart))
never turns the indicator yellow by itself; only an unmet name does. The
indicator is only a summary — select Squad (or run `awman squad list`
/ `awman squad env`) to see which task or name.

---

## Watching and attaching to a running task

Only a **currently running** agent can be watched or attached to — a finished
run has no terminal to replay (its output stays in the per-run logs). A task has two
things that can be running at once:

- **The evaluation agent** — the agent deciding whether the task is
  met, before any workflow has been generated.
- **The generated workflow's containers** — once the evaluation agent has
  decided to act.

### In the TUI

You don't need a command to watch a run: open its task tab in [Squad](#squad-in-the-tui). The
tab follows the run from the evaluation leader into the workflow it starts,
including parallel steps, with the full workflow overview, countdowns and Workflow
Control Board (see [Squad task tabs](05-workflows.md#squad-task-tabs)). It
is the same tab in every TUI connected to the daemon.

To watch a run from an ordinary tab, enter `squad attach <task>` or
`attach task_…`. Without a step or container filter, this opens a separate
view of the running task tab with its live controls. Detaching or closing the
view returns to your original tab. See
[Attaching to a running workflow](05-workflows.md#attaching-to-a-running-workflow).

The dashboard has no attach key; task tabs replace it.

### From the CLI

```sh
awman squad attach issue-triage
```

This opens the current agent terminal served by the daemon, using the same
viewer as `awman attach task_…`. Squad agents always run with a PTY, so you
see the agent's terminal UI. With parallel steps, choose a particular terminal
by step name or container name:

```sh
awman squad attach issue-triage --step implement
awman squad attach issue-triage --container awman-squad-issue-triage-abc123
awman squad attach issue-triage --read-only --annotation source=monitor
```

The viewer preserves the daemon's input-control rules. Use `--read-only` to
watch without requesting input or resizing the agent's terminal.

If a run is in progress but its terminal is still starting, attach displays
`Waiting for agent terminal to start…` and checks for up to ten seconds.
It waits only for that run. Cancellation, run completion or replacement ends
the wait with an explanation; a timeout asks you to try again. An idle or
unknown task, an invalid selector once containers are known, and daemon or
transport errors are reported directly. The viewer closes when its selected
terminal exits; attach again to view the next step or run.

The viewer is pinned to the run it first found: it never moves to a later run of
the same task.

Detaching with **Ctrl-C** or **Ctrl-\\** or closing your terminal ends only your local viewer.
The daemon and its containers continue running, and you can attach again.
Detaching never stops the run; closing a task's tab in the TUI does (see
[Closing a running task's tab](#closing-a-running-tasks-tab)).

### Several TUIs at once

Squad's tabs are held by the daemon, so any number of TUIs can show them together.
Each TUI keeps its own focus, scrolling and window layout (which container windows are
maximized, for example), but the run itself is shared: the countdown seconds,
dialogs, workflow state and terminal output are the same everywhere. The first TUI to
answer a dialog or dismiss a countdown settles it for all of them. Closing a running
task's tab stops the run for everyone; hiding the close notice with **Esc** affects
only the TUI where you pressed it.

Any TUI can claim the focused task terminal by typing into it or explicitly
resizing the terminal window. Control transfers to that TUI, and the previous
holder can claim it back the same way. Watching a task tab by itself leaves
the current holder's input and terminal size alone.

Late attach replays up to the last 256 KiB of terminal output per agent
terminal, subject to the viewer's own scrollback limit (10,000 lines by default
in the TUI). When older bytes have been evicted, awman marks the history as
truncated with the notice “earlier output was not retained; scrollback starts
later”; the oldest retained bytes may be trimmed to a safe terminal boundary.
The history is held in memory: a daemon restart loses it, and the run
is recorded as interrupted. Redraw-heavy full-screen programs can produce noisy
scrollback. If such a program is still on its alternate screen and replay is
truncated, awman withholds replayed history and shows the current screen
instead.

All supported runtimes use the daemon terminal service for these viewers.
Several viewers can watch a terminal, subject to its input-control rules.
If the daemon disconnects, the viewer closes; reconnect after the daemon is
available. Per-run logs remain available for output from a finished agent.

---

## Guardrails for unattended execution

Because your squad works with nobody watching, it applies a fixed set of
guardrails to every run rather than leaving them optional:

- **Mount scope is captured once, at creation, and never widened later.**
  A custom workspace that is a repository root is the repository root, so
  `--mount-scope cwd` and `--mount-scope gitroot` name the same directory
  there. Every other workspace mounts directly; there is no repository root to
  widen to. If a captured repository disappears or discovery finds a different
  enclosing repository, editing its prerequisites and running it fail clearly.
  Recreate the task with the intended workspace. Older tasks bound inside a
  repository without a captured repository boundary also require recreation.
- **Worktree isolation follows the workspace type.** A custom workspace that
  is a Git repository *root* always runs in its own isolated worktree, exactly
  as `--worktree` does for a manual `exec workflow` run — see [Security &
  Isolation](04-security-and-isolation.md#worktree-isolation). The default
  durable workspace, custom non-Git directories, and subdirectories of a
  repository are mounted directly and never use a worktree. This decision is
  made when the task is created.
- **Every run is autonomous and PTY-backed.** A run never waits for a person to
  answer a permission prompt, so the evaluation leader and every generated
  workflow run under the same auto-advance guardrails as `--yolo` — see
  [Permission modes](03-agent-sessions.md#permission-modes). An agent that
  goes quiet starts the standard stuck detection and 60-second yolo
  countdown; if it stays idle the run advances past it automatically, exactly
  as a dynamic workflow would. The countdown's start, cancellation, and
  auto-advance are recorded in the daemon log (never each tick). Agents still
  run in a terminal-sized PTY, so a task tab or attach shows the real interactive
  agent interface. Runs start and continue without an attached viewer,
  including on Windows.
- **A run's status follows what actually happened.** A run is recorded as
  `failed` — and the task backs off — when its generated workflow exits
  non-zero: a step container that crashes, a setup step marked
  `abort_on_failure` that fails, any teardown step failure, or an engine
  error. A container that the yolo countdown moved past is *not* a failure,
  for workflow steps and for the evaluation leader alike: the step is marked
  succeeded and the run continues. If the countdown kills the leader before
  it has written a verdict, the run is recorded as `not triggered` with a
  warning in the daemon log rather than as a failure. A leader that exits
  non-zero on its own is a failed run even if it had already written a
  verdict. A setup step *without* `abort_on_failure` that fails does not fail
  the run — the workflow author marked it best-effort — but its failure is
  still logged with the path to its output.
- **The durable workspace is preserved.** Squad never clears task files
  between runs. The task workspace is also mounted at the stable
  `context(workflow)` location, including for custom-workspace tasks.
- **Credentials are only ever injected at container startup**, the same as
  any other agent container, and are never written into a task's
  persistent directory where they'd survive across runs.
- **The experimental builtin runtime (`runtime.kind` `builtin`; Apple Silicon, or Linux x86_64 with KVM) works with squad, with limits.** Squad runs its agents there and serves their terminals through the daemon, as on other runtimes. Its tasks need imported images. Squad imports images from the configured source. With `runtime.builtin.builder.enabled` and a local `docker-local` or `apple-local` source, it builds missing or stale task images before importing them. With the builder disabled, prepare the source images before running the task. Registry, archive and remote Docker sources are import-only. Like Apple Containers, a builtin session can be reattached only while the awman process that launched it (the squad daemon, for squad tasks) is still running; if the daemon exits, the agent VMs it launched stop with it. On macOS the squad daemon runs in the background under launchd, so macOS may ask for folder access again after every awman upgrade if a task's workspace is under `~/Desktop`, `~/Documents` or another protected folder; see [The macOS binary, Gatekeeper and permissions](11-runtimes.md#the-macos-binary-gatekeeper-and-permissions). See [Runtimes: Builtin microVM](11-runtimes.md#builtin-microvm-experimental).

---

## Configuring squad

Squad has no settings block of its own. In the **global** config
(`~/.awman/config.json`), the `workflows.dynamic` keys set which agents and
models your squad may use and the standing instructions every task evaluation
must follow, and `daemon.features.squad` tunes the daemon:

```json
{
  "workflows": {
    "dynamic": {
      "agentsToModels": {
        "claude": ["claude-opus-4-8", "claude-sonnet-4-6"]
      },
      "defaultLeader": "claude::claude-opus-4-8",
      "guidance": ["Keep automated changes focused."]
    }
  },
  "daemon": { "features": { "squad": { "maxConcurrentEvaluations": 2 } } }
}
```

| Key | Meaning |
|-----|---------|
| `workflows.dynamic.agentsToModels` | The agents and models squad is allowed to schedule. A task's own `--agent`/`--model` override still wins if set; this is the default pool, not a hard allowlist against per-task overrides. |
| `daemon.features.squad.maxConcurrentEvaluations` | How many task evaluations can run at once across the whole daemon. |
| `workflows.dynamic.defaultLeader` | The `agent::model` used for a task's evaluation when the task doesn't specify its own. |
| `workflows.dynamic.guidance` | Standing instructions applied to **every** task evaluation and every workflow it generates — the same mechanism as [dynamic workflow guidance](06-dynamic-workflows.md#guidance), injected as a bulleted "Developer Guidance" block in the agent's prompt. |

This is all global rather than per-repo, because your squad watches
tasks across every repo you point it at. Editing this block takes
effect on the daemon's next scheduling tick — no restart needed. If a live
reload finds malformed or unreadable global config, the scheduler reports the
config error once per distinct error and does not admit new evaluations on
that tick. `awman daemon status` also shows the current reload error until a
valid reload clears it. It continues to observe existing runs and resumes scheduling after
a valid config reload; if the error later recurs, it is reported again. The
scheduler does not silently substitute defaults or keep a last-known-good
config. See
[Configuration: Squad feature configuration](07-configuration.md#squad-feature-configuration)
for the full field reference, validation rules, and how to edit it with
`awman config set`.

---

## The shared daemon

Squad is a feature of the shared awman daemon. The TUI can start the daemon
when Squad needs it; for a long-running setup, enable the feature and
start the daemon explicitly:

```sh
awman config set daemon.features.squad.enabled true
awman daemon start --background
awman daemon status
```

The daemon can run squad, worker, and engine features together. Enable or
disable each feature with
`awman config set daemon.features.<name>.enabled true|false`; details are in
[The daemon](16-daemon.md). Use `awman daemon stop` to let running work drain,
or `awman daemon stop --now` to cancel running worker and squad jobs first.
Squad itself is a single resident presence in the daemon: its dashboard and task
tabs exist once, and every TUI connected to the daemon shows the same set (see
[Several TUIs at once](#several-tuis-at-once)). The task tabs are served over the
owner-only local socket, not through network listeners or API keys.

Daemon output is available with `awman daemon logs` and
`awman daemon logs --follow`.

If the disk fills up, `awman squad --headless` says that runs cannot be recorded; see
[When the disk is full](16-daemon.md#when-the-disk-is-full).

Task and run records remain in the shared database under
`~/.awman/data/awman.db`. Squad task output and workspace files remain under
`~/.awman/squad/`; the daemon log is under `~/.awman/daemon/`.

### When a listener does not serve squad

If Squad reports that squad is not available through the listener you are connected to, awman looks at the current status of that listener and, when it can, shows the exact change to make while keeping the features the listener already serves, so squad is added to the list rather than replacing it. If awman cannot read that listener's current features (the status is unavailable or out of date), it does not guess a replacement: it tells you to inspect `awman status` and `awman config show`, then edit `daemon.network.listeners.<name>.features` yourself so that it lists every feature you want, including `squad`.

## Authenticating network clients

The squad CLI and TUI use the owner-only local listener and need no API key.
Network access is configured at the daemon level and uses named API keys.
Create and list keys through the local API client:

```sh
awman daemon api keys.create name=build-host
awman daemon api keys.list
```

The plaintext key is returned only by `keys.create`. Store it in the remote
client configuration. To rotate it, create a replacement, update clients, then
delete the previous key by its `key_…` ID:

```sh
awman daemon api keys.delete id=key_…
```

The network listener is TLS-only and may be unavailable in builds where it is
not wired yet. See [The daemon: Network listener](16-daemon.md#network-listener)
for configuration and security details.

## Watching what your squad is running

Agents your squad launches — both the evaluation agent and the workflow it
generates — are visible in `awman agents status` and `awman agents list`,
marked with a `squad:<task>` source instead of `session`, so you can always
tell what your squad is doing versus what you started yourself. See
[Agent Sessions: Monitoring running agents](03-agent-sessions.md#monitoring-running-agents).

---

[← Runtimes](11-runtimes.md) · [Next: Cleaning Up →](13-cleaning-up.md)
