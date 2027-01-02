# Overlays

Overlays give agent containers access to host resources — directories, environment variables, skills, and persistent context directories. Each workflow step can add its own, so every step gets only what it needs.

---

## Overview

An overlay "opens a door" from the container into the host, mounting a directory, injecting an environment variable, or making a skill available. Unlike most container configurations, overlays from all sources are **additive** — your global config, per-repo config, `AWMAN_OVERLAYS` environment variable, `--overlay` flags, and per-step overlays all combine into a single final resource list.

Overlays are expressed using a unified syntax that works anywhere: `dir()`, `ssh()`, `docker()`, `env()`, `skill()`, and `context()` expressions. No matter where you configure them — config file, environment variable, CLI flag, or workflow TOML — the syntax is consistent.

Work-server leases have a narrower overlay policy: `exec.overlays` may request
`env(NAME)` and named `skill(name)` only; all other overlay kinds are refused.
Lease context is provided by the WorkItem's `context` field, not by a
`context()` overlay. See [Workers and work servers](17-workers-and-work-servers.md#lease-workitem-and-result-shapes)
for the per-server environment and skill review rules.
The same env and skill review applies to server-supplied workflow TOML and
generated or resumed dynamic workflows before their steps start. Lease env
requests cannot use runtime-control, loader, interpreter, proxy, or terminal variable names
such as `DOCKER_HOST`, `PATH`, `LD_PRELOAD`, `HTTPS_PROXY`, or `TERM`.

---

## Overlay types

### `dir(host:container[:permission])`

Mounts a host directory into the container at a specified path.

**Syntax:**
```
dir(HOST_PATH:CONTAINER_PATH[:ro|rw])
```

- `HOST_PATH` — absolute, `~/`-prefixed (expanded to your home directory), or relative to the session's working directory.
- `CONTAINER_PATH` — absolute path inside the container (or `~/` for the container user's home).
- `permission` — optional; `ro` (read-only) or `rw` (read-write, the default).

**Examples:**
```
dir(/var/data:/mnt/data:ro)
dir(~/personal-prompts:/mnt/prompts)        # read-write: no permission given
dir(/shared/fixtures:/workspace/fixtures:rw)
```

If the host path does not exist when you launch the session, awman exits with an error before launching any container — this catches typos and missing prerequisites (such as `~/.ssh`) early instead of letting Docker silently auto-create an empty mount source.

`dir()` never mounts awman's own state: the config home (global configuration and the projects folder), the data home (approval, trust and lease records) or a directory that contains one, such as your home directory. The shared knowledge stores under `<awman home>/context/global` and `context/repo` are the exception, and project context stores are reached only through [`context(project)`](#contextproject-and-repository-context-in-a-project). In a named project, `dir()` also refuses credential stores (`~/.ssh`, `~/.aws`, `~/.gnupg`, `~/.password-store`, `~/.docker`, `~/.kube` and similar); use `ssh()` or `env()` instead. The same checks apply to setup and teardown containers.

### `docker()`

Gives the agent the host Docker daemon by mounting its socket (`/var/run/docker.sock`, or the named pipe on Windows) into the container, so the agent can build and run containers itself. It replaces the removed `--allow-docker` flag.

```sh
awman chat --overlay 'docker()'
awman exec workflow ./release.toml -o 'docker()'
```

Quote the expression in a shell: parentheses are shell syntax. `docker()` takes no arguments; `docker(/path)` or any other argument is refused with `invalid overlay spec 'docker(…)': docker() takes no arguments`, and a `dir()` overlay that names a Docker socket is still refused.

**Expanded rights.** An agent with the Docker daemon can start containers with any host mount and so modify files outside its workspace, including other worktrees' Git metadata. The [worktree linkage protection](04-security-and-isolation.md#git-in-agent-containers) does not cover it. Before each agent that has the grant starts, awman prints:

```
awman warning: docker() gives the agent access to the host Docker daemon. It can start containers with additional host mounts and modify files outside this workspace, including other worktrees' Git metadata. Worktree mount protection does not cover this access.
```

The warning goes to stderr (status log in the TUI, a warning event over the API, prefixed with the step in workflows), appears once per agent however many places declared it, and is not hidden by `--json` or headless mode.

**Where it takes effect.** Only you grant it: `--overlay`/`-o` on the command, `--set overlays=…`, `AWMAN_OVERLAYS`, or `overlays` in your global `~/.awman/config.json`. A grant applies to every agent in that command. In a repository's or project's config, a workflow file, a dynamic workflow or a squad task, `docker()` is only a request, so a cloned repository cannot give itself the Docker daemon. Without your grant the run continues without it and warns `docker() in <source> does not grant host Docker access; pass --overlay 'docker()' or set it in ~/.awman/config.json`. Work-server leases and worker-run workflows never accept it.

**Refusals.** It is refused with `--read-only-workspace` (or a named project's `--plan`) because the daemon can write to the workspace, and on runtimes with no Docker bridge: Apple Containers and the builtin runtime, whichever source declared it.

**Migrating from `--allow-docker`.** The flag is removed everywhere, including API requests. Using it fails before anything launches with `--allow-docker has been removed. Pass --overlay 'docker()' instead (or add "docker()" to `overlays` in ~/.awman/config.json).` Replace it in scripts, aliases and CI with `--overlay 'docker()'`, or add `"docker()"` to your global `overlays` if you always want it.

### `ssh()`

Mounts your SSH key directory into the container for Git operations and SSH-based tools.

**Syntax:**
```
ssh()
```

This grants a read-only mount of `~/.ssh` from the host at `~/.ssh` inside the container. It takes no arguments.

**Why:** When your workflow needs to push code to a remote repository or authenticate via SSH, you need access to your private keys. `ssh()` makes this automatic without manual directory wiring.

**Example use case:**
```toml
[[teardown]]
type = "push_branch"
overlays = ["ssh()"]
```

**Security:** SSH keys are always mounted read-only. The host `~/.ssh` must be a real directory, not a symlink. The agent cannot modify or replace your keys, only use them for authentication.

### `env(VAR_NAME)`

Injects a host environment variable into the agent container's environment.

**Syntax:**
```
env(VAR_NAME)
```

- `VAR_NAME` — the exact name of the environment variable on the host (e.g., `GITHUB_TOKEN`, `ANTHROPIC_API_KEY`).
- Multiple vars are expressed as multiple `env()` calls — not comma-separated inside one call.

**Examples:**
```
env(GITHUB_TOKEN)
env(ANTHROPIC_API_KEY)
```

Multiple vars in different sources (comma-separated in `AWMAN_OVERLAYS`, repeated CLI flags, or multiple array entries):
```
env(GITHUB_TOKEN), env(ANTHROPIC_API_KEY)
```

If the named variable is not set on your host, it is silently absent from the container environment — this is not an error. This lets you list optional variables that may only be set in some contexts (CI vs. local development).

For a squad task, "your host" means something different: the value is
resolved by the **squad daemon**, not by whatever shell ran `awman squad add`
or `awman squad edit`. The daemon is a long-lived background process, so it
needs its own copy of any `env(VAR)` name a task declares, kept in sync as
your shells come and go. See [Squad: Task environment
values](12-squad.md#task-environment-values) for how a value reaches the
daemon, what it means when the daemon doesn't have one yet, and how to check
or fix that with `awman squad env`. A squad task's leader agent is shown in its
prompt which of the task's `env()` names the daemon actually holds a value for
— see [Squad: What the leader agent is told about
them](12-squad.md#what-the-leader-agent-is-told-about-them).

**Example use case:**
```toml
[[teardown]]
type = "create_pull_request"
overlays = ["env(GITHUB_TOKEN)"]
```

### `skill(*)`

Mounts hand-authored global awman skills into the agent container. In a Default session, choose pulled libraries explicitly with `skill(LIBRARY)` or `skill(LIBRARY/SKILL)`. In a named project, this wildcard also includes pulled library skills.

**Syntax:**
```
skill(*)
```

This makes every hand-authored skill in `~/.awman/skills/` (each directory with a `SKILL.md`) available inside the container. Each delivered skill appears under its own name in the agent's skills directory; unrelated files outside skill folders are not included. Pulled libraries are stored below `.library/`. In a Default session, add their references explicitly, for example `skill(*), skill(superpowers)`.

### `skill(name)`

Mounts a single named skill into the agent container.

**Syntax:**
```
skill(NAME)
```

- `NAME` — a hand-authored skill name, a pulled library name, or a pulled library and skill separated by `/`.
- Multiple named skills are expressed as multiple `skill()` calls — not comma-separated inside one call.

**Examples:**
```
skill(lint)
skill(review)
skill(fetch)
skill(superpowers)
skill(superpowers/brainstorming)
```

Multiple skills:
```
skill(lint), skill(review)
```

`skill(superpowers)` mounts every skill in the pulled library. `skill(superpowers/brainstorming)` mounts only the `brainstorming` skill from that library. Each skill appears in the agent's skills directory under its own name. For example, Claude sees `~/.claude/skills/brainstorming/SKILL.md`, not `~/.claude/skills/superpowers/brainstorming/`, because agents only discover skills at that depth. A hand-authored skill takes precedence when it has the same name as a pulled library, so `~/.awman/skills/superpowers/` wins over `~/.awman/skills/.library/superpowers/`.

awman delivers one skill per name. If two of the skills you request share a name, for example a hand-authored `review` and `skill(team)` where the `team` library also has a `review`, the launch goes ahead: awman delivers one and warns you which was left out. A skill you named beats one that arrived through `skill(*)` or a whole library, a hand-authored skill beats a library skill, and between two libraries the one whose name sorts first wins. A skill you request also replaces a same-named skill in the agent's own skills folder for that session, with a warning. See [Skill collisions and warnings](03-agent-sessions.md#skill-collisions-and-warnings).

**Which skills a named project delivers.** A project launch delivers the skills of one selected setup source automatically: `<project>/.awman/skills` for project-owned setup, or a folder of the primary repository for primary-repository setup (`skills.setupDir`, then the folders the agent scans, then `.agents/skills`). Global skills are added only by `skill(*)` or a named `skill()`. Only folders holding a `SKILL.md` count: a missing or empty setup folder contributes no skills and adds no mount, and adding a skill there turns automatic delivery on at the next launch. Explicit `skill()` requests for global and library skills work the same whether or not the project has any setup skills. A selected setup skill replaces the whole same-named global or library skill, helpers included, with a warning. A secondary repository is never selected as a source, but your repositories are mounted unchanged, so an agent may still discover skill folders in any of them. See [Skills in a project](03-agent-sessions.md#skills-in-a-project).

A skill directory that is a link to somewhere outside `~/.awman/skills/` (or, for a library skill, outside that library) is refused rather than followed.

To receive skills you request, the agent must have a skills directory. Every builtin agent does. A [custom agent](15-custom-agents.md) needs `settings.skills_dir` for an explicit `skill(...)` request. Without one, awman refuses before image preparation with `skill_delivery_unsupported`, naming the requested skill or skills and suggesting that you remove the overlay or set `settings.skills_dir`. In a named project, `skill(*)` is refused the same way if it resolves skills that must be delivered. An empty `skill(*)` request needs no skills directory. In a Default session that means no hand-authored global skills; in a named project it means no global or library skills to deliver. A project's automatic setup skills are skipped with a warning, including alongside `skill(*)` when no global or library skills remain to deliver.

In Default sessions too, a nonempty `skill(*)` request without a destination
is refused before image preparation.

Settings from `settings.host_dir` are copied to private writable storage;
delivered skills are read-only. In named projects, a `skills_dir` that is
equal to or above `host_dir` is refused when there are skills to deliver,
because the read-only mount would hide writable settings. Use a separate
destination or nest skills beneath the settings directory, such as
`settings.host_dir = ".pi/agent"` and
`settings.skills_dir = ".pi/agent/skills"`. See [custom agent
settings](15-custom-agents.md#settings) for the full geometry rule and
[agent sessions](03-agent-sessions.md#skills-in-a-project) for the refusal text.

Pulled libraries and their skills are read from `~/.awman/skills/.library/<library>/`, using the subdirectory selected when the library was pulled. A named skill that cannot be found is reported before the container launches. Names can contain at most one `/`; `skill(a/b/c)` is rejected with `skill(name) supports at most one '/' (library/skill); got 'a/b/c'`. Each part of the name must be a plain directory name: empty, `.` and `..` parts (as in `skill(superpowers/..)`) are rejected with `skill(name) segments must not be empty, '.' or '..'`.

**awman's builtin skills.** `awman new skill --pull builtin` (or `--pull awman`) pulls the skills that ship with awman, such as `create-custom-agent`, into `~/.awman/skills/.library/awman/` as a shallow, sparse clone of just the `skills/` tree (older Git versions fall back to a plain shallow clone, with a warning). Mount them like any pulled library: `skill(awman)` for all of them, or `skill(awman/create-custom-agent)` for one. `--subdir` cannot be combined with the builtin library. Re-run the same command to refresh it. If you author your own `~/.awman/skills/awman/` directory, it takes precedence over the builtin library for `skill(awman)` and `skill(awman/...)`. See [Custom Agents](15-custom-agents.md#letting-an-agent-write-it-for-you).

### `context(scope[@key][:permission])`

Grants agent containers access to a persistent context directory on the host and delivers system prompt instructions explaining the context's purpose.

Context overlays combine a **directory mount** (persistent files on the host) with **system prompt injection** (agent-specific delivery of context instructions), unified into a single overlay expression. This allows agents to access both shared knowledge and per-project accumulated context.

**Syntax:**
```
context(SCOPE[@KEY][:ro|rw])
```

- `SCOPE` — one of `global`, `project`, `repo`, or `workflow`:
  - `global` — persistent cross-project developer preferences (`~/.awman/context/global/`)
  - `project` — knowledge shared across the repositories of a named [project](01-concepts.md#projects) (`~/.awman/context/project/<project-id>/`); see [`context(project)`](#contextproject-and-repository-context-in-a-project)
  - `repo` — repository-specific context (`~/.awman/context/repo/{owner}/{repo}/`, derived from the `origin` remote and lowercased; `_local/{dirname}` when there is no remote)
  - `workflow` — per-workflow shared workspace for multi-agent coordination (`~/.awman/context/workflows/<run-id>/`)
- `@KEY` — optional, `repo` only. Selects a **keyed** repo context instead of the one inferred from the `origin` remote (see [Keyed repo context](#keyed-repo-context)). `context(global@x)`, `context(project@x)` and `context(workflow@x)` are rejected.
- `permission` — optional; `ro` (read-only) or `rw` (read-write, default).

**Examples:**
```
context(global)        # personal preferences, read-write
context(repo)          # repository context, read-write
context(project)       # named-project context, read-write
context(project:ro)    # named-project context, read-only
context(workflow:ro)   # workflow workspace, read-only
context(global:rw)     # personal preferences, explicit read-write
context(repo@shared-notes)     # keyed repo context, read-write
context(repo@shared-notes:ro)  # keyed repo context, read-only
```

**What happens when you use `context()`:**

1. awman mounts a directory into the container so the agent can read and (if `rw`) write files there.
2. awman injects a system prompt explaining what the context directory is, how to use it, and what files might be inside.
3. The directory and prompt are automatically managed by awman — you don't need to create them manually.

**Agent system prompt support:**

Most agents natively support system prompt injection. If your agent does not (a custom agent whose definition uses `delivery = "none"`), awman still mounts the context directory, but the agent will not be automatically notified via system prompt — you can reference the mounted directory in your prompt manually. For details, see [Context overlays in depth](#context-overlays-in-depth) below.

**Note on `rw` vs `ro`:**

- `context(global)`, `context(project)` and `context(repo)` default to `rw` because they are designed for agents to write accumulated knowledge back for future sessions.
- `context(workflow)` is typically `rw` so agents can share state between steps.
- Use `:ro` for read-only access if you want to ensure agents cannot modify the context directory (e.g. in CI/CD or shared environments).

#### `context(project)` and repository context in a project

`context(project)` gives every session in a named project one shared directory, for decisions and conventions that span its repositories. Use it alongside `context(repo)`, which stays specific to a repository:

```json
{ "overlays": ["context(project)", "context(repo)"] }
```

| Overlay | Mounted at | Host directory |
|---|---|---|
| `context(project)` | `/awman/context/project` | `~/.awman/context/project/<project-id>/` |
| `context(repo)`, primary repository | `/awman/context/repo` | That repository's usual context directory |
| `context(repo)`, each other repository | `/awman/context/repos/<slug>` | That repository's usual context directory |

- **Named projects only.** In the Default project, `context(project)` is refused with `context(project) requires a named project`. A workflow that uses it anywhere is checked before its first step.
- **One directory per project.** It follows the project, not its name or repositories: renaming it, changing the primary, using worktrees or running again all see the same notes. Another project gets another directory, even if it shares a repository. Deleting the project keeps the directory.
- **`context(repo)` covers every repository.** The others get the same permission as the primary, and the agent is told where each is mounted. A key (`context(repo@<key>)`) names the primary repository's directory only.
- **Read-only runs.** Under `--plan` or `--read-only-workspace`, the project and repository contexts are mounted read-only, whatever permission you asked for. Global and workflow contexts keep their own permission.
- **Use the overlay, not `dir()`.** A `dir()` overlay cannot mount the project context storage. In a named project it also cannot reach a repository context directory unless the same launch mounts that directory through `context(repo)`: an alias of another repository's context, of the parent `context/repo` folder, or of a repository a step leaves out with `repos` is refused.

Squad tasks and work-server leases cannot use `context(project)`.

#### Keyed repo context

By default `context(repo)` is **origin-inferred**: awman derives the directory from the `origin` remote, so every checkout of the same repository shares `~/.awman/context/repo/{owner}/{repo}/`.

`context(repo@<key>)` names the directory yourself. It lives at `~/.awman/context/repo/_keyed/<key>/`, independent of any remote, so unrelated checkouts, forks, or repositories with different remotes can share one set of notes. A key is 1–128 characters from `a-z`, `0-9`, `.`, `_` and `-`, starting with a letter or digit (`^[a-z0-9][a-z0-9._-]{0,127}$`). An invalid key stops the command before any container launches.

The same directory is what the [Context API](09-api-and-remote-mode.md#context-api) reads and writes, so a script or service can seed notes before a run and collect what the agent learned afterwards.

An API session created with a `context_key` already selects its keyed directory. `context(repo)` (or `context(repo@<same key>)`) then mounts it; naming a different key in the overlay is ignored with a warning, because the session key wins. A session key on its own mounts nothing — you still need a `context(repo…)` overlay to give the agent access.

**Parallel jobs on one key.** Agents write straight to the directory on disk, so when two jobs run `rw` against the same key the last writer wins for each file and earlier edits to that file are lost. Use `context(repo@<key>:ro)` for parallel jobs, and let one job (or your own tooling, through the API) update the notes. A command's [`context_changes`](09-api-and-remote-mode.md#command-context-changes) show which files it changed.

#### Workflow scratch notes over the API

Notes that workflow steps leave in `/awman/context/workflow/` can be read over the API while the command runs and after it finishes; see [Workflow scratch notes](09-api-and-remote-mode.md#workflow-scratch-notes). Access is read-only, and the notes are removed some time after the command's session is purged, so copy out anything you want to keep.

---

## Configuration sources

Overlays can be configured in these places, and awman reads them in this order:

| Order | Source | Example |
|-------|--------|---------|
| 1 | Global config `~/.awman/config.json` | `"overlays": ["dir(~/shared:/mnt/shared:ro)"]` |
| 2 | [Project config](07-configuration.md#projects), in a named project | `"overlays": ["context(project)"]` |
| 3 | Per-repo config `.awman/config.json` (in a named project, the primary repository's; skipped with project-owned setup) | `"overlays": ["skill(lint)"]` |
| 4 | `AWMAN_OVERLAYS` environment variable (the derived variable for the `overlays` key) | `export AWMAN_OVERLAYS="dir(/data:/mnt:ro),env(TOKEN)"` |
| 5 | `--overlay` CLI flags | `--overlay "ssh()" --overlay "env(GITHUB_TOKEN)"` |
| 6 | Workflow-level `overlays` | `overlays = ["context(repo)"]` at the top of a workflow file |
| 7 | Per-step overlays in workflows | `overlays = ["ssh()"]` in TOML |

In a named project, the repositories are already mounted at `/workspace/repos/<slug>` (see [the project layout](03-agent-sessions.md#what-is-mounted)). An overlay whose container path would cover or sit inside one of those mounts, `/awman/project`, `/awman/context/project` or `/awman/context/repos` is refused.

---

## Merge semantics

All sources are **additive** — they are combined into a single final list. No source can remove or loosen what an earlier one added. Where two entries collide:

### Directory overlays

When different sources mount the **same host path**:
- The mount keeps the container path from the **first** source that named it (in the order above), so a later source cannot move it.
- The **more restrictive permission always wins** — `:ro` beats `:rw` in either direction. A flag or step cannot escalate a `:ro` mount to `:rw`.

Different host paths mapped to the **same container path** are both passed to the runtime; one shadows the other, so avoid it.

### Overlays and workspace exclusions

A directory overlay can conflict with a [workspace exclusion](07-configuration.md#workspace-exclusions) when its host source would expose an excluded path, or its container destination overlaps an excluded target. awman prints one warning for each distinct conflict, naming the path, the contributing sources and what it decided.

| Where the overlay came from | Result for this launch |
|---|---|
| `-o` / `--overlay`, or the same request made directly in the TUI or API, even if the overlay is also configured | The mapping is honored, with a warning that it overrides only the conflicting part of the exclusion for this launch. |
| Configuration (any layer, in either order, including the same file as the exclusion) | The exclusion is kept, the conflicting overlay is skipped and a warning names the skipped mapping. |

For a checkout at `/foo` that excludes `bar`, this overrides the exclusion for that mapping on one launch:

```sh
awman chat -o 'dir(/foo/bar:/foo/bar)'
```

Only the conflicting part is overridden. The example adds your host `bar` at `/foo/bar` in the container, but `bar` in the workspace (`/workspace/bar`) is still excluded. To use your host copy in place of the excluded directory for one launch, map it onto that location:

```sh
awman chat -o 'dir(/foo/bar:/workspace/bar)'
```

The next launch without the flag honors the saved rule again. Neither decision changes your configuration. Other exclusions, read-only restrictions and every independent [mount check](04-security-and-isolation.md#overlay-mounts) still apply.

### Skills overlays

Skills use **union/additive** semantics:
- If *any* source specifies `skill(*)`, all hand-authored global skills are mounted. In a Default session, pulled libraries require an explicit library or library/skill reference. In a named project, `skill(*)` also includes pulled library skills, with the same collision precedence as named requests.
- Named skills from all sources are accumulated. If global config specifies `skill(foo)` and a per-step overlay specifies `skill(bar)`, both `foo` and `bar` are mounted.
- When `skill(*)` is active from any source, named hand-authored skills are already included; named pulled libraries and library skills are still mounted alongside them.

Requested skills that share a name never stop a launch; see [Skill collisions and warnings](03-agent-sessions.md#skill-collisions-and-warnings).

If a session needs a pulled library, use its explicit `skill(library)` or `skill(library/skill)` reference instead of relying on `skill(*)`.

### Environment variable overlays

Environment variable names are deduplicated by name. If multiple sources list the same `env(VAR)`, the final result includes that variable exactly once.

### Context overlays

Context overlays use **union** semantics — all specified scopes are mounted and all prompts are combined. If the same scope appears in multiple sources (e.g. `context(global)` in both global config and a step's overlays), it is mounted once, with the permission (and, for `repo`, the key) from the first source that named it. The combined system prompt always presents scopes in the order: global, project, repo, workflow.

---

## Global config

**Path:** `~/.awman/config.json`

```json
{
  "overlays": [
    "dir(~/shared-prompts:/mnt/prompts:ro)",
    "env(ANTHROPIC_API_KEY)",
    "skill(*)"
  ]
}
```

This configuration applies overlays to every agent session on your machine, in addition to any per-repo overlays.

### Table reference

| Field | Type | Default | Description |
|-------|------|---------|-------------|
| `overlays` | string array | `[]` | List of overlay expressions to apply to all sessions. Merged additively with per-repo, `AWMAN_OVERLAYS`, and `--overlay` flags. |

---

## Per-repo config

**Path:** `.awman/config.json` (in the repository root)

```json
{
  "overlays": [
    "skill(lint)",
    "skill(review)",
    "env(GITHUB_TOKEN)"
  ]
}
```

This configuration applies overlays to all agent sessions in this repository only. It merges additively with the global config, so if your global config specifies `skill(*)` and your repo config specifies `skill(lint)`, both are effective (the wildcard mounts everything).

### Table reference

| Field | Type | Default | Description |
|-------|------|---------|-------------|
| `overlays` | string array | `[]` | List of overlay expressions for this repo. Merged additively with global config, `AWMAN_OVERLAYS`, and `--overlay` flags. |

---

## Environment variable

Set `AWMAN_OVERLAYS` in your shell profile to inject overlays without modifying any config file:

```sh
export AWMAN_OVERLAYS="ssh(),dir(~/team-data:/mnt/data:ro),env(GITHUB_TOKEN),skill(fetch)"
```

Expressions are comma-separated. They are added to the config-file overlays and any `--overlay` flags. `--set overlays=…` adds to them the same way, and applies to one invocation only.

---

## CLI flag

The `--overlay` flag is available on all agent-launching commands: `chat`, `exec prompt`, and `exec workflow`. Every command that accepts `--overlay` also accepts its short form, `-o`. Pass either form once per expression:

```sh
awman chat -o "ssh()" -o "env(GITHUB_TOKEN)"
```

Or comma-separate multiple expressions in a single flag:

```sh
awman chat --overlay "ssh(),env(GITHUB_TOKEN),skill(lint)"
```

Flag overlays are added to the config and `AWMAN_OVERLAYS` overlays, and to any workflow and step overlays.

`awman squad add` also accepts repeatable `--overlay` flags, and the squad
interview offers the same overlay step. These task overlays are saved with
the task and applied to its evaluation and workflow containers, together with
the other overlay sources. See [Squad: Giving your squad a task](12-squad.md#giving-your-squad-a-task)
for the task-creation flow; this page remains the authoritative reference for
overlay syntax and merge behavior.

---

## Workflow step overlays

In workflow TOML or YAML files, each step can define its own `overlays` array:

**TOML example:**
```toml
[[step]]
name = "research"
prompt = "Research the topic..."
overlays = ["ssh()", "skill(search)", "skill(fetch)"]

[[step]]
name = "write"
prompt = "Write the report..."
overlays = ["dir(/data/reports:/workspace/reports:rw)", "skill(*)"]
```

**YAML example:**
```yaml
steps:
  - name: research
    prompt: "Research the topic..."
    overlays:
      - "ssh()"
      - "skill(search)"
      - "skill(fetch)"
  
  - name: write
    prompt: "Write the report..."
    overlays:
      - "dir(/data/reports:/workspace/reports:rw)"
      - "skill(*)"
```

Per-step overlays merge additively with all other sources (global, repo, `AWMAN_OVERLAYS`, flags, workflow-level). A step cannot remove or loosen an overlay another source added.

### Workflow-level overlays

Workflows can specify a top-level `overlays` array that applies to every step in the workflow:

**TOML example:**
```toml
[workflow]
title = "Multi-step implementation"

overlays = ["context(repo)", "context(workflow)"]

[[step]]
name = "plan"
prompt = "Plan the implementation..."

[[step]]
name = "implement"
prompt = "Implement according to the plan..."

[[step]]
name = "test"
prompt = "Test the implementation..."
```

**YAML example:**
```yaml
title: Multi-step implementation
overlays:
  - "context(repo)"
  - "context(workflow)"

steps:
  - name: plan
    prompt: "Plan the implementation..."
  
  - name: implement
    prompt: "Implement according to the plan..."
  
  - name: test
    prompt: "Test the implementation..."
```

Workflow-level overlays apply to every step, alongside each step's own overlays. This is useful for context overlays that you want all steps to share (e.g. `context(repo)` so every agent in the workflow has access to the project's accumulated knowledge).

### Setup and teardown steps

Setup and teardown steps (the phases that run before and after workflow steps) also support overlays:

**TOML example:**
```toml
[[setup]]
type = "run_shell"
command = "apt-get update"
overlays = ["dir(/cache:/var/cache:rw)", "env(DEBIAN_FRONTEND)"]

[[teardown]]
type = "push_branch"
overlays = ["ssh()"]

[[teardown]]
type = "create_pull_request"
overlays = ["env(GITHUB_TOKEN)"]
```

Setup and teardown steps use `dir()`, `ssh()`, and `env()` overlays — their own plus those from config, `AWMAN_OVERLAYS` and `--overlay`. `skill()` and `context()` entries are ignored there: they only mean something to an agent.

---

## Common use cases

### Git operations with SSH

When your workflow pushes branches or interacts with SSH-based Git hosts:

```toml
[[teardown]]
type = "push_branch"
overlays = ["ssh()"]
```

The `ssh()` overlay mounts `~/.ssh` into the container, making your private keys available for Git authentication.

### GitHub API operations

When your workflow creates pull requests or interacts with GitHub:

```toml
[[teardown]]
type = "create_pull_request"
overlays = ["env(GITHUB_TOKEN)"]
```

The `env(GITHUB_TOKEN)` overlay injects your GitHub token so the step can authenticate to the GitHub API.

### Anthropic API authentication

When your agent needs an Anthropic API key:

```json
{
  "overlays": ["env(ANTHROPIC_API_KEY)"]
}
```

Set `ANTHROPIC_API_KEY` in your shell environment; awman passes it into the agent container.

### Personal skills library

To make your custom skills available in every session:

**Global config** (`~/.awman/config.json`):
```json
{
  "overlays": ["skill(*)"]
}
```

All skills you've created with `awman new skill` now appear as slash commands in every agent session.

### Personal developer context

To share your personal coding preferences, style rules, and past-mistake notes across all projects:

**Global config** (`~/.awman/config.json`):
```json
{
  "overlays": ["context(global)"]
}
```

Create `~/.awman/context/global/` and add files documenting your preferences (e.g. `coding-style.md`, `common-mistakes.md`). Every agent you run will receive your guidance automatically via system prompt, without needing to duplicate it across project-specific `CLAUDE.md` files.

### Project-specific context

To give agents access to your project's accumulated architecture notes and team knowledge:

**Per-repo config** (`.awman/config.json`):
```json
{
  "overlays": ["context(repo)"]
}
```

awman maintains `~/.awman/context/repo/{owner}/{repo}/` automatically. After each agent session, you can add or update files in this directory (e.g. `architecture.md`, `gotchas.md`). Future agents working on the project will be guided by this accumulated knowledge.

### Selective skills in a workflow

When different steps need different skills:

```toml
[[step]]
name = "lint"
prompt = "Lint the code..."
overlays = ["skill(lint)"]

[[step]]
name = "review"
prompt = "Review the PR..."
overlays = ["skill(review)"]

[[step]]
name = "refactor"
prompt = "Refactor the code..."
overlays = ["skill(lint)", "skill(refactor)"]
```

Each step only mounts the skills it needs, keeping resource access minimal.

### Shared team data

Mount shared reference data or fixture files:

```json
{
  "overlays": [
    "dir(/var/team-data/fixtures:/mnt/fixtures:ro)",
    "dir(~/team-templates:/mnt/templates:ro)"
  ]
}
```

---

## Context overlays in depth

Context overlays give you and your agents a persistent, shared workspace on disk — combined with automatic system prompt instructions explaining what that workspace is and how to use it. They solve a recurring problem: how do you avoid re-explaining the same project context, developer preferences, or workflow state to every agent you run?

A context overlay is three things at once:

1. **A directory on your host** — persistent files you create and manage, located under `~/.awman/context/`.
2. **A system prompt** — automatically injected into the agent's instructions, explaining the context and what files to expect.
3. **A unified syntax** — expressed as `context(scope[:permission])`, just like every other overlay.

The four scopes:

| Scope | Location | Purpose | Shared across |
|-------|----------|---------|----------------|
| **global** | `~/.awman/context/global/` | Personal coding preferences, style rules, recurring mistakes to avoid | All projects and workflows |
| **project** | `~/.awman/context/project/<project-id>/` | Cross-repository decisions and conventions | All sessions in one named [project](01-concepts.md#projects) |
| **repo** | `~/.awman/context/repo/{owner}/{repo}/` | Project-specific architecture notes, gotchas, accumulated team knowledge | All agents working on this repo |
| **workflow** | `~/.awman/context/workflows/<run-id>/` (one per workflow run) | Shared state and coordination between steps in a multi-agent workflow | All steps in the same workflow run |

Your squad keeps each task's durable context in
`~/.awman/squad/tasks/{name}/workspace/`. It is a task-scoped location in
addition to the ordinary global, repo, and workflow contexts. A task's
workspace is long-lived: it is created once and reused for every evaluation
of that task, including when the task's primary workspace is a custom folder.
It is never recreated for each run. See [Squad: Task workspaces](12-squad.md#task-workspaces)
for how this location is selected and preserved.

### When to use each scope

**Global context** (`context(global)`) — standing guidance that applies everywhere: personal coding style, common gotchas you've learned to avoid, architectural patterns you always want followed, links to frequently-referenced docs. Example: a `~/.awman/context/global/coding-style.md` that says "Always use async/await, never callbacks." Every agent you run, in any project, reads it.

**Project context** (`context(project)`) — knowledge that belongs to several repositories at once: the contract between a service and its clients, release order, shared naming. Keep knowledge about a single repository in its repository context.

**Repo context** (`context(repo)`) — repository-specific knowledge worth preserving: architecture decisions unique to this codebase, known workarounds and technical debt, team conventions that differ from your personal style, notes from previous agent sessions ("we tried X, it failed because Y"). Example: after an agent refactors your auth layer, you add notes to `~/.awman/context/repo/myorg/myproject/auth-layer.md` so the next agent avoids the pitfalls the previous one discovered.

Resuming a workflow reuses its invocation's scratch files, including notes from previous attempts or commands. A fresh invocation gets a separate directory. Context reads support an awman home reached through a symbolic link; links inside the context tree are refused.

**Workflow context** (`context(workflow)`) — multi-step coordination where each step needs to see which steps completed, notes left by earlier steps, and a shared workspace. Example: a `plan` step writes `/awman/context/workflow/plan.md`, the `implement` step reads it and builds accordingly, the `document` step reads both. No step re-discovers what earlier steps decided.

The dynamic workflow leader and its repair attempts share this directory with
the generated steps. Setup and teardown `on_failure` agents also receive the
workflow's context and instructions to read and contribute notes when this
overlay is active. Their prompts identify the planning or remediation phase;
remediation prompts include the current workflow progress. Explicit `:ro`
permissions still apply.

### System prompt injection

When you use `context()`, awman automatically injects a section into the agent's system prompt explaining the context directory and what to do with it. The exact wording may vary slightly; the shapes are:

**Global context prompt** — explains that `/awman/context/global` is the developer's personal, cross-project workspace, instructs the agent to read all files at the start of the task, and encourages it to write back significant insights or mistakes for future sessions.

**Project context prompt** — explains that `/awman/context/project` holds knowledge shared across the project's repositories, states whether it is writable, and asks the agent to read it first and (when writable) record cross-repository decisions there.

**Repo context prompt** — explains that `/awman/context/repo` holds knowledge specific to the current project, maintained collaboratively by the developer and prior agents, and instructs the agent to read it for orientation and write back decisions and discoveries.

**Workflow context prompt (dynamic)** — regenerated for each step with live progress, e.g.:

```
## Workflow Context

You are running as part of the multi-agent "Build API Implementation" workflow,
managed by awman.

Your current step: implement (step 2 of 3)

Workflow progress:
  [✓] plan — completed
  [→] implement — in progress (this is you)
  [○] test — pending

You have access to a shared workflow context directory mounted at /awman/context/workflow.
Every agent step in this workflow shares this directory and can read and write files there.

Instructions:
1. At the start of your task, read any files left by previous steps in
   /awman/context/workflow — intermediate results, shared state, scripts, or instructions.
2. Write your outputs, notes, and any state that later steps will need into
   /awman/context/workflow, using descriptive file names.
3. You are one step in a coordinated workflow — produce your deliverables reliably,
   document what you produced, and leave the workspace ready for the next step.
```

### Setting up context directories

**Global** — create the directory and add files describing your standing guidance:

```sh
mkdir -p ~/.awman/context/global
```

Useful files: `coding-style.md` (language conventions), `common-mistakes.md` (gotchas to avoid), `decision-log.md` (standing decisions like "we use Postgres, not SQLite, in user-facing code"). Then enable it in `~/.awman/config.json`:

```json
{ "overlays": ["context(global)"] }
```

**Repo** — after working with an agent on a project, capture project knowledge:

```sh
mkdir -p ~/.awman/context/repo/myorg/myproject
```

Useful files: `architecture.md` (layered design, module boundaries), `gotchas.md` (known traps, e.g. "changing a workflow step's name breaks resumption"). Enable it in the repo-local `.awman/config.json`:

```json
{ "overlays": ["context(repo)"] }
```

**Workflow** — these directories are created automatically per workflow invocation; you don't set them up by hand. Reference them in the workflow's overlays and have steps read/write `/awman/context/workflow/`:

```toml
[workflow]
title = "Implement Feature"
overlays = ["context(global)", "context(repo)", "context(workflow)"]

[[step]]
name = "plan"
prompt = "Review the repo context at /awman/context/repo. Write a detailed plan to /awman/context/workflow/plan.md."

[[step]]
name = "implement"
prompt = "Read /awman/context/workflow/plan.md and implement it. Write progress notes alongside it."

[[step]]
name = "document"
prompt = "Read the plan and notes from /awman/context/workflow/ and write user-facing docs."
```

### Agent system prompt support

Most awman-compatible agents support system prompt injection natively, so the context prompt is delivered automatically. If an agent doesn't, awman still mounts the context directory — you just reference it manually in your prompt.

**Native injection:**

| Agent | Delivery method |
|-------|-----------------|
| **claude** | CLI flag `--append-system-prompt-file` (recommended) |
| **codex** | CLI flag `--config developer_instructions=<text>` |
| **opencode** / **opencode-v2** | Auto-reads `AGENTS.md` in the mounted context directory |
| **cursor** | Auto-reads `AGENTS.md` in the mounted context directory |
| **copilot** | Env var `COPILOT_CUSTOM_INSTRUCTIONS_DIRS` |
| **antigravity (agy)** | CLI flag `--add-dir` + auto-reads `AGENTS.md` |
| **aw** | CLI flag `--append-system=TEXT`; a manifest hook must grant `{add-dir}` to read the files ([details](03-agent-sessions.md#aw-agent-wasm)) |

**No native injection** (directory mounted, prompt not auto-delivered — reference it manually): [custom agents](15-custom-agents.md) whose definition uses `delivery = "none"`.

**Degraded support** (replaces the entire system prompt rather than appending; awman prepends a baseline preamble to restore tool guidance, and logs a `warning` at startup): **cline**. Prefer `claude` for the smoothest context experience.

### Read-only vs read-write

Context overlays default to **read-write (`rw`)** because the entire point is to **accumulate knowledge** across sessions — an agent should be able to update `common-mistakes.md`, add notes after a complex task, or leave files for the next workflow step. Making them read-only by default would defeat that purpose.

Use `:ro` when you want to share guidance without letting agents modify it:

- **CI/CD pipelines** — `context(repo:ro), context(global:ro)` so agents read project knowledge but don't write to shared context.
- **Shared/untrusted environments** — `context(global:ro)` to share your preferences without letting the agent add to them.
- **Archival/reference** — `context(repo:ro)` for a directory meant to stay fixed.

### Managing context effectively

**Good practices:** keep files short and focused (one topic per file); write for future-you (assume no prior context); link to code (commits, paths, line numbers); explain *why*, not *what*; curate periodically and remove outdated guidance; for teams, consider version-controlling context files in the repo.

**Avoid:** context bloat (dumping every thought turns signal into noise); stale guidance ("we tried X, it failed" after you've fixed X); secrets in context files (never store API keys or passwords); vague notes ("be careful with auth" vs "`refresh_token()` mutates state under the state lock").

### Context FAQs

- **Works with the TUI?** Yes — context overlays behave identically in TUI, CLI, and API modes.
- **Two workflows at once?** Each invocation gets its own `/awman/context/workflow/` directory keyed by the workflow UUID; they don't interfere.
- **Share across teams?** Not directly — context lives under `~/.awman/` on your host. For team context, add it to the repo's `docs/`, check context files into the repo, or use shared mounted directories.
- **How big can files be?** No hard limit, but keep them readable; split files that exceed a few thousand lines.
- **Binary files?** Technically allowed, but not useful — context is for human-readable guidance (Markdown, JSON, YAML).

---

## Path expansion

### Host-side `~` expansion

Paths starting with `~/` are expanded to your home directory when the overlay is parsed:

```
dir(~/my-data:/container/data:ro)  →  dir(/home/alice/my-data:/container/data:ro)
ssh()                              →  read-only typed mount of /home/alice/.ssh at ~/.ssh
```

This expansion happens at parse time, so the paths are absolute in all downstream layers.

### Container-side `~/` expansion

Container paths starting with `~/` are expanded at container launch time using the agent's home directory:

```
dir(/host/data:~/data:ro)
```

`~/` becomes the agent image's home directory, read from the image (or its `Dockerfile`), falling back to `/root/` when none can be found. This keeps `ssh()` and other `~/`-based paths in the right place whether the image runs as root or as a named user.

---

## Error handling

### Malformed expressions

A malformed overlay expression stops the command before any container launches. The error names the offending entry and the reason, for example:

```
invalid overlay spec 'notvalid': expected 'host:container' or 'host:container:perm', got 'notvalid'
invalid overlay spec 'skill()': skill() requires an argument; use skill(*) to mount all skills or skill(name) for a specific named skill
invalid overlay spec 'env(A, B)': env() takes one argument; use separate env() calls for multiple vars
invalid overlay spec 'context()': context() requires a scope argument: context(global), context(project), context(repo), or context(workflow)
invalid overlay spec 'context(global@x)': a context key is allowed only with repo scope
invalid overlay spec 'context(global:rx)': unknown permission 'rx' in 'context(global:rx)'; expected 'ro' or 'rw'
```

### Missing host paths

If a configured host path does not exist when you launch the session:

```
overlay host path '/nonexistent/data' does not exist (resolved to '/nonexistent/data')
```

The launch fails rather than asking the runtime to create an empty bind-mount source.
If a directory is optional across environments (for example, CI versus a local
machine), add the overlay only in the environments where that path exists.

### Missing named skills

If a named skill is neither a hand-authored skill nor a pulled library:

```
named skill 'nonexistent' not found in ~/.awman/skills or ~/.awman/skills/.library
```

For a library skill, the error identifies both the library and the missing skill, for example:

```
skill 'brainstorming' not found in library 'superpowers' (looked for a SKILL.md in ~/.awman/skills/.library/superpowers/skills/brainstorming)
```

A skill is a directory containing a `SKILL.md`; a directory inside a library
without one is reported the same way. The command exits before the container
launches.

### `AWMAN_OVERLAYS` errors

If `AWMAN_OVERLAYS` contains a malformed expression, the error quotes the variable so you know to fix your shell profile:

```
invalid overlay spec 'AWMAN_OVERLAYS: skill()': skill() requires an argument; use skill(*) to mount all skills or skill(name) for a specific named skill
```

### Removed forms

The `--allow-docker` flag was removed in favour of `--overlay 'docker()'` (see [`docker()`](#docker)); passing it is a usage error that prints the replacement. The old object form, `{ "overlays": { "skills": true, "directories": [...] } }`, is a config parse error. Use the array form, `"overlays": ["skill(*)", "dir(...)"]`. The `skills()` expression is also gone (use `skill(*)`), and the old `envPassthrough` field is rejected as an unknown config key (the error points at `env()` overlay entries); use `env()` overlay expressions instead.

---

## Workflow source order example

Given a realistic setup:

**Global config** (`~/.awman/config.json`):
```json
{ "overlays": ["dir(~/team-shared:/mnt/shared:ro)", "context(global)"] }
```

**Per-repo config** (`.awman/config.json`):
```json
{ "overlays": ["skill(lint)", "context(repo)"] }
```

**Environment**:
```sh
export AWMAN_OVERLAYS="env(GITHUB_TOKEN)"
```

**CLI invocation**:
```sh
awman exec workflow workflow.toml --overlay "ssh()"
```

**Workflow** (top-level):
```toml
overlays = ["context(workflow)"]

[[step]]
overlays = ["skill(review)"]
```

**Merged result for this step:**
- Directories: `/home/alice/team-shared:/mnt/shared:ro` (from global config)
- Skills: `lint` (from repo config) + `review` (from step)
- Environment: `GITHUB_TOKEN` (from `AWMAN_OVERLAYS`)
- SSH: `~/.ssh:~/.ssh:ro` (from CLI flag)
- Context: `global` (from global config) + `repo` (from repo config) + `workflow` (from workflow level)
- Combined system prompt: global context instructions, then repo context instructions, then workflow context instructions

---

## Security considerations

- `docker()` is the one overlay that reaches beyond the container's files: it hands the agent the host Docker daemon, which can modify anything outside the workspace. It warns before every launch and is granted only by you (see [`docker()`](#docker)).
- All overlay mounts are printed in the full Docker command before each session — you always see exactly what is mounted.
- `:ro` (read-only) prevents the agent from modifying the overlaid directory. Skills are always read-only.
- Only use `:rw` when the task genuinely requires write access to that directory.
- Environment variable overlays are masked in displayed commands (values shown as `***`) to avoid leaking secrets in logs. Values of 8 or more characters are also masked in the output of agents and of setup and teardown steps. This minimum is the same for every secret, whatever its source, so use secrets of at least 8 characters: a shorter one is not hidden. If a value is a JSON object, such as a service account key, every string of 20 or more characters in it is masked on its own too. An ordinary setting of 8 or more characters is masked wherever it appears, and a number of 8 or more digits can make an agent's JSON output invalid.
- SSH keys are always mounted read-only — the agent cannot modify or replace your keys, only use them for authentication.
- **Context overlays (`rw` default):** Because `context(global)`, `context(project)` and `context(repo)` default to read-write, agents can persist files to your host that will be automatically injected into future agent runs. This is intentional — it allows agents to accumulate and refine knowledge. Use `:ro` (e.g. `context(repo:ro)`) if you want read-only context in CI/CD or shared environments. See [Context overlays in depth](#context-overlays-in-depth) for more details on managing context.

See [Security & Isolation](04-security-and-isolation.md) for additional details on container transparency and isolation.

---

## Overlays under the builtin runtime

The [builtin microVM runtime](11-runtimes.md#builtin-microvm-experimental) resolves overlays exactly as Docker does — same sources, precedence, merge rules, permissions, and conflict handling — and then mounts the result into the VM:

- A `dir()` overlay (and `ssh()`, which is a read-only directory mount) becomes a directory mount; `skill()` and `context()` directories likewise. `ro` and `rw` are honored.
- A single file becomes a single-file mount. The file's parent directory is never mounted to make it visible.
- Nested destinations are mounted parent-first, so a mount inside another mount works.
- `env()` overlays are set in the environment of the agent process.
- Agent settings (the sanitized Claude, Antigravity, and other staged directories) and system-prompt files or directories are delivered the same way, through these mounts; their guest location comes from the imported image's `HOME`. A missing or non-absolute `HOME` in the image is refused.
- A Unix socket, FIFO, or device node can never be an overlay source — only regular files and directories can be mounted — and `docker()` is rejected.

Mounts appear in the VM owned by the image's `USER`. If the image declares a named user (as the awman templates do), awman resolves it to a numeric id from the image's own `/etc/passwd` and `/etc/group`, and refuses to launch if it can't. See [Parity limits](11-runtimes.md#parity-limits-versus-docker-and-apple-containers) for what differs from Docker.

---

## Troubleshooting

### "overlay host path ... does not exist" error

If you see this error for a path that should exist, check:
- Is the path spelled correctly?
- Is it an absolute path or properly `~`-expanded?
- Does the host path actually exist? Try `ls -la /path/to/check`.

### Skills not available in container

- Is `skill(*)` or `skill(skillname)` configured?
- For a hand-authored skill, does it exist in `~/.awman/skills/<name>/`?
- For a pulled library, does it exist in `~/.awman/skills/.library/<library>/` and is the requested library or library/skill name correct?
- Check the launch warnings: another skill with the same name may have [taken its place](03-agent-sessions.md#skill-collisions-and-warnings).
- Check the full Docker command printed before the session — it should include `-v` mounts for each skill.

### Git operations failing with "Permission denied"

- Is `ssh()` configured in the step's overlays (or elsewhere)?
- Does `~/.ssh` exist on your host?
- Is the SSH key in `~/.ssh/id_ed25519` or equivalent?

### Environment variable not present in container

- Is `env(VAR_NAME)` configured?
- Is the variable set in your current shell? Try `echo $VAR_NAME`.
- If the variable is unset on the host, it is silently absent from the container — this is not an error, by design.

### Context directory not visible in container

- Is `context(global)`, `context(project)`, `context(repo)`, or `context(workflow)` configured?
- `context(project)` needs a tab in a named project.
- Check the full Docker command printed before the session — it should include `-v` mounts for `/awman/context/...`.
- The context directory is auto-created if it doesn't exist. If directory creation fails (permission denied), awman will report an error.

### Agent not receiving context system prompt

- Is your agent one that supports system prompt injection? See [Context overlays in depth](#context-overlays-in-depth) for which agents support native injection.
- For agents that support it (e.g. `claude`), is `context(...)` configured?
- If your agent doesn't support native injection (a custom agent whose definition uses `delivery = "none"`), the context directory is still mounted; reference it manually in your prompt.

### Context files not being updated

- Is the context overlay `rw` (read-write)? By default they are `rw`, but check your config.
- The context directory is writable by agents. Files written by one session will be visible to the next session.
- If you want to prevent agents from modifying context, use `:ro` (e.g. `context(repo:ro)`).


## Overlays and settings profiles

With `--settings-profile NAME`, provider settings mounts come from that execution's
private [profile](03-agent-sessions.md#settings-profiles) copy instead of your host
directories. Supported settings are sanitized on import and again before retention;
executable hooks, plugins, credentials and permissive approval rules are excluded.
Unsupported restrictive rules cause a refusal so that a deny or ask policy is never
silently lost. Feature flags that Claude Code caches in `~/.claude.json` and its
top-level usage counts there are left out and are not treated as rules. Only the
execution copy is mounted; profile manifests and saved snapshots stay outside the
container.

- **Overlays cannot replace profile settings or history.** A `dir()` overlay whose
  destination is a profile-managed settings or history path is refused.
- **Credentials still follow your overlays.** An `env()` overlay, or the agent's normal
  authentication selection (`agents.auth.mode`), supplies credentials for each execution.
  They are never copied into the saved profile, so changing an `env()` overlay changes the
  next run's credential without touching saved history.
- **`--plan` and mounted settings.** With `--plan`, an overlay or settings mount that would
  replace an inspected OpenCode config file is refused (`agent_mode_conflict`) because it could
  change the starting mode.
- **`--read-only-workspace`.** Overlays that expose a runtime control socket or its protected
  parents are refused; see [`--read-only-workspace`](03-agent-sessions.md#--read-only-workspace).

---

[← Configuration](07-configuration.md) · [Next: API & Remote Mode →](09-api-and-remote-mode.md)
