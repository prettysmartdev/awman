# Configuration

awman has one configuration tree. Every setting is a dotted key such as `agents.stuckTimeout` or `daemon.features.worker.push.workDirs.allow`, and the same key means the same thing everywhere it appears: in the JSON config files, in `awman config`, in `--set`, in the TUI config dialog, in a derived `AWMAN_*` environment variable, and in the daemon's `GET /v1/config` response. You rarely need to edit the files by hand: `awman config` can view and change almost everything.

---

## The config files

| File | Path | Holds |
|---|---|---|
| Global | `$AWMAN_HOME/config.json` (default `~/.awman/config.json`) | Settings for everything on this machine, including the machine-level settings (runtime, daemon, remotes) |
| Project | `<AWMAN_HOME>/projects/<folder>/config.json` | A named [project](#projects): its repositories, and settings for its sessions. The Default project has no file |
| Repository | `<git_root>/.awman/config.json` | Settings for one repository; created by `awman init`; commit it so the team shares the setup |
| Squad task | `<AWMAN_HOME>/squad/tasks/<name>/config.json` | Settings for one [squad](12-squad.md) task; written when you answer the agent and model questions in `awman squad add` |

A running TUI tab or API session reloads its files (global, repository and, in a named project, project) before each command. Edits made after the session opened take effect on the next command. If a file is invalid, that command fails and the session keeps its last valid configuration until you fix the file.

Each file is JSON that mirrors the dotted keys as nested objects. A key written as `agents.stuckTimeout` is stored as:

```json
{ "agents": { "stuckTimeout": "30s" } }
```

A repository file:

```json
{
  "agents": {
    "default": "claude",
    "launchMode": "stdio",
    "stuckTimeout": "60s",
    "yolo": { "disallowedTools": ["Bash"] },
    "flags": { "codex": ["--config", "model_reasoning_effort=high"] }
  },
  "runtime": { "dockerfile": "docker/Dockerfile.base" },
  "overlays": ["env(ANTHROPIC_API_KEY)", "dir(/data/fixtures:/mnt/fixtures:ro)"],
  "tui": { "scrollbackLines": 10000 },
  "workItems": {
    "dir": "docs/work-items",
    "template": "docs/work-items/0000-template.md",
    "source": "github"
  },
  "workflows": {
    "maxConcurrentSteps": 3,
    "dynamic": {
      "agentsToModels": { "claude": ["claude-opus-4-8", "claude-sonnet-4-6"] },
      "defaultLeader": "claude::claude-opus-4-8",
      "guidance": ["Never spawn more than two agents in parallel."]
    }
  },
  "worktree": {
    "onDirtyMergeTarget": "ask",
    "mergeFix": { "onFailure": "agent", "promptTemplate": "prompts/merge-fix.md" }
  }
}
```

A global file:

```json
{
  "agents": { "default": "claude", "acpFallback": "error" },
  "runtime": { "kind": "docker" },
  "overlays": ["skill(*)", "env(ANTHROPIC_API_KEY)"],
  "workItems": {
    "providers": {
      "team": {
        "baseUrl": "https://tracker.example.com/api/work-items",
        "tokenEnv": "TEAM_TRACKER_TOKEN"
      }
    }
  },
  "daemon": {
    "maxConcurrentJobs": 2,
    "features": {
      "worker": {
        "enabled": true,
        "push": { "workDirs": { "allow": ["/home/user/my-project"], "roots": ["/home/user/projects"] } }
      }
    }
  },
  "remote": {
    "default": "prod",
    "targets": { "prod": { "url": "https://ci.example.com:9876", "apiKey": "a3f8b2c1..." } }
  }
}
```

### A config file that doesn't parse

A `config.json` that isn't valid JSON, that contains an unknown key, or that fails validation is an error — awman never falls back to defaults you didn't write, and it never silently ignores a key it doesn't recognise. The error names the file and the key, and lists the valid keys at that level. If the key is one that moved in an earlier release, the message says where it went:

```text
unknown config key `agentStuckTimeout` in /repo/.awman/config.json; valid keys here: agents, daemon, overlays, remote, runtime, tui, workItems, workServers, workflows, worktree; `agentStuckTimeout` moved to `agents.stuckTimeout` ("30s")
```

Fix the file (or restore the repository one from git) and try again. A key placed in a file that may not hold it (a `daemon.*` key in a repository file, say) is rejected the same way, naming the files that may. `config set` refuses any edit that would make a file invalid, so this only happens after a hand edit.

---

## Precedence and merge rules

For any setting, the highest-priority source that defines it wins:

```text
command-line flag  >  --set  >  environment variable  >  squad task file  >  repo file  >  project file  >  global file  >  built-in default
```

The project file exists only in a named project. If the project uses project-owned setup, the repo file is left out of this chain; see [Precedence in a named project](#precedence-in-a-named-project).

- **Flags** such as `--agent`, `--model` or `--yolo` are per-invocation intent and beat everything for the setting they name.
- **`--set key=value`** overrides one config key for one invocation. It is repeatable and accepted by every command. See [`--set`](#--set-and-derived-environment-variables).
- **Environment variables** named after the key (`AWMAN_AGENTS_STUCK_TIMEOUT`) override files.
- **The squad task file** only exists for squad evaluations and only holds task-scope keys.
- **Repo and global files** are merged key by key: a leaf the repo sets replaces the global leaf; leaves the repo doesn't mention are inherited.

How values combine:

- **Scalars, lists and maps replace; they don't merge.** A repo `agents.yolo.disallowedTools` list completely replaces the global one — even an empty list. To inherit the global list, omit the key from the repo file. A map such as `agents.flags` or `remote.targets` is replaced as a whole by a higher layer that sets it; to change one entry, set that entry's key (`agents.flags.codex`) — in a file, an entry the higher layer doesn't mention falls through only when the higher layer doesn't define the map at all. The exception is `tui.integrations`: each integration's block is resolved on its own, setting by setting, so a repo that sets `tui.integrations.rex.enabled` keeps every other integration's global settings (and Rex's other global settings).
- **Two keys are additive.** `overlays` and `workflows.dynamic.guidance` concatenate across layers (global, then project, then repo, then task, then environment, then `--set`), with duplicates dropped, keeping the first occurrence. `AWMAN_OVERLAYS=ssh()` therefore *adds* to the overlays in your files. The table below marks them "(additive)". `workflows.dynamic.guidance` may hold at most 50 entries after merging.
- **`null` resets.** A `null` from a higher layer (`--set agents.default=null`) puts the key back to its built-in default.
- **Scope limits where a key may live.** Each key has a scope. A `global` key may appear only in the global file. A `repo` key may appear in the global or repo file. A `task` key may also appear in a squad task file. A project file may hold the same settings as a repo file. Credential policy (`agents.auth.*`), `runtime.*`, `tui.*`, `daemon.*`, `workServers.*` and `remote.*` are never task scope.
- **Repo files can only narrow trust-sensitive settings.** A repository file ships with the checkout and may be untrusted, so it cannot widen credential and network policy the global file sets: it may only narrow `network.hostPorts` (a subset of the global list) and `runtime.builtin.network.*` (a stricter `mode`, a subset of the global `allow` list), and `workflows.prerequisites.*` follows the narrowing rules in [Workflow prerequisites](#workflow-prerequisites).

### Live and restart-only keys

The **Live** column of the [reference table](#reference-all-keys) says whether a running daemon picks a change up without restarting. `awman config set` of a live key tells the running daemon to reload (`POST /v1/config/reload`) and prints `applied to the running daemon`. A key that is not live prints `restart the daemon to apply`. A daemon keeps the `--set` overrides it was started with across reloads, and a reload that finds an invalid file leaves the running configuration untouched.

Job capacity is live: `daemon.maxConcurrentJobs` is the shared cap, and
`daemon.features.engine.maxConcurrentJobs`, `daemon.features.squad.maxConcurrentJobs`
and `daemon.features.worker.maxConcurrentJobs` limit each feature. For example,
`awman config set daemon.maxConcurrentJobs 12 --global` updates the running
daemon without a restart. Raising a cap allows queued jobs to start; lowering
one lets current jobs finish and holds new admissions until usage falls below
the new limit. `workServers.<name>.maxConcurrentJobs` also reloads live and limits
new leases from that server. Environment and startup `--set` overrides still
take precedence over file edits.

### Settings fixed for an awman process

A few settings choose machinery that a running awman process builds once, so they bind to the process rather than to each command:

- `runtime.kind` (which runtime runs agents),
- `runtime.builtin.stateDir` (only when the runtime is `builtin`; also `AWMAN_RUNTIME_BUILTIN_STATE_DIR`), and
- `agents.auth.refresh.enabled`, `.threshold` and `.tick`.

These keys are global-only: set them in the global config file, an environment variable or a startup `--set`, never in a repository or project config file. Every awman process (a one-shot CLI command, the TUI, the daemon and the squad daemon) resolves them once at startup with the normal precedence, so the same command behaves the same from every surface. Everything else in the reference table (builtin `network`, `vcpus`, `memory`, `rootDisk`, `mountQuota`, image sources and `builder.enabled`, agent choice, flags, workflow and automation settings) is resolved per session and keeps working per command.

A command submitted to a process that is already running cannot change them. A `--set` in the TUI command box or in an API command's `args` that differs from what the process is running is refused before anything is created (over the API: HTTP 409, code `process_scoped_setting`):

```text
`runtime.kind` is fixed for this awman process (running with docker; requested builtin). Restart awman with `--set runtime.kind=builtin` (for example `awman --set runtime.kind=builtin` or `awman daemon start --set runtime.kind=builtin`), or change the global config and restart.
```

A request that names the value the process already uses is accepted (equivalent durations such as `60s` and `1m` count as equal). A repository or project config file that sets one of these keys is a configuration error naming the key; move the value to the global config. `awman config set` can still write a process-scoped key for the next start, but a reload does not apply it (`restart the daemon to apply`).

An invalid or unavailable runtime is never replaced by Docker. If the global file is malformed, edit it directly. Repairing `runtime.kind` itself needs no override and no runtime: `awman config set runtime.kind <value> --global` (or `config unset runtime.kind --global`) reads and writes only the global file, even when its current value is removed or unusable. It saves the choice without starting it, and warns if `AWMAN_RUNTIME_KIND` is set, because the environment overrides the file.

---

## Projects

A named [project](01-concepts.md#projects) groups several repositories and has its own configuration. Create one in the [TUI](02-using-the-tui.md#creating-a-project). The Default project has no folder and no file: it uses the repository and global files described above.

Named projects work on macOS and Linux, not Windows, and need a [runtime that supports them](11-runtimes.md#projects-and-runtimes).

### The project folder

Each project has a folder under `projects/` in awman's config home: `~/.awman/projects/<folder>/`, or the matching place under `AWMAN_HOME` or `XDG_CONFIG_HOME` (see [Where awman keeps its files](#where-awman-keeps-its-files)). The folder name is derived from the project name when the project is created and does not change if you rename the project.

On Unix, awman makes its own data home private to your account before creating a project. If the existing directory is owned by you but permits group or other access, awman removes those permissions. It refuses a linked or foreign-owned directory. Project creation checks the private approval store before saving a project folder.

Its `config.json` has two parts:

```json
{
  "project": {
    "schemaVersion": 1,
    "id": "6f1c2a9e-8d54-4b0a-9c1f-2e7b5a3d4c10",
    "name": "Payments",
    "repos": [
      {
        "id": "1b9d6bcd-bbfd-4b2d-9b5d-ab8dfbbd4bed",
        "slug": "api",
        "source": { "kind": "local", "root": "/home/me/code/api" },
        "mountScope": "gitRoot"
      },
      {
        "id": "7c9e6679-7425-40de-944b-e07fc1f90ae7",
        "slug": "web",
        "source": { "kind": "local", "root": "/home/me/code/web" },
        "mountScope": "gitRoot"
      }
    ],
    "primaryRepoId": "1b9d6bcd-bbfd-4b2d-9b5d-ab8dfbbd4bed",
    "setupSource": "primaryRepo"
  },
  "agents": { "default": "claude" }
}
```

- The **`project`** section defines the project: its name, repositories (`mountScope` is `gitRoot` or `directory`), primary repository and `setupSource` (`primaryRepo` or `project`). It decides what gets mounted, so awman manages it and requires [approval](#editing-and-approving-a-project) for outside changes. It cannot be set with `config set`, `--set` or environment variables.
- Everything else is **ordinary settings**, using the same keys as a repository file. Global-only keys are rejected.

### Precedence in a named project

The highest source that defines a setting wins:

| Setup source | Order, highest first |
|---|---|
| Primary repository | flag, `--set`, environment, **primary repo file**, **project file**, global file, default |
| Project-owned | flag, `--set`, environment, **project file**, global file, default |

The primary repository is the one chosen for the tab. Other repositories' files do not supply ordinary settings, and with project-owned setup neither does the primary's, except for work-item settings.

**Work-item settings use the same rule in both setup modes:** defaults → global → primary repository → project overrides. Each setting inherits separately, so setting only `workItems.dir` in the project keeps the primary's source and template. Task, environment and command overrides still take priority. HTTP provider definitions remain global-only.

Restrictions are the exception. In both modes, the `runtime.builtin.network.*` and `workflows.prerequisites.*` restrictions in the project file and in **every** bound repository's `.awman/config.json` apply together, within the limits your global settings allow. Adding or switching the primary repository cannot drop one. If they cannot be satisfied, the command stops and names the repository and key.

The project creation preview checks every bound repository config before saving. An invalid file, including one with an old `agent` key, must be fixed in that repository; use `agents.default` for the default agent. A project already created with such a file can open tabs after the file is corrected.

Relative paths in settings:

- **Project-owned setup:** `runtime.dockerfile` resolves from the project folder and must be inside it.
- **Primary-repository setup:** paths resolve from the primary repository, except that a path set in the project file resolves from the project folder. Set `runtime.dockerfile` in the repository file: the Dockerfile must be inside the primary repository.
- **Work-item paths, in either setup mode:** `workItems.dir` and `workItems.template` resolve from the primary repository root, including values set in the project. The default directory is `aspec/work-items`; without an explicit template, awman uses `0000-template.md` in that directory. Absolute paths may point inside the primary repository or the awman project folder. Other paths are refused. Creating or editing an item in the project folder requires project-owned setup so the agent can access it.

For example, if the primary repository is `/code/api`, an unset directory means `/code/api/aspec/work-items`. A primary setting of `requests` changes it to `/code/api/requests`; a project override of `planned` changes it to `/code/api/planned`. An absolute project override of `/code/api/planned` selects the same directory.

### Choosing the setup source

A project makes **one** choice that covers its whole setup. There are no separate choices per file, and another bound repository can never be the source.

| Comes from | Primary repository (`primaryRepo`, default) | Project-owned (`project`) |
|---|---|---|
| Settings, except work items | Primary repo's `.awman/config.json`, over the project file | The project folder's `config.json` |
| Base Dockerfile | Primary repo's `Dockerfile.dev` | The project folder's `Dockerfile.dev` |
| Agent Dockerfiles | Primary repo's `.awman/Dockerfile.<agent>` | The project folder's `.awman/Dockerfile.<agent>` |
| Image build context | Primary repo | The project folder |
| Images | The primary repo's usual images | `awman-project-<folder>-<id>:latest` and `awman-project-<folder>-<id>-<agent>:latest` |
| [Custom agent](15-custom-agents.md) definitions | Primary repo | The project folder |
| Home for the project's own workflow files | Primary repo | The project folder |

With **primary-repository setup**, setup follows each tab's primary repository. Prepare the images as usual with `awman ready` in that repository.

With **project-owned setup**, creating the project adds `config.json`, a `Dockerfile.dev` from awman's template, and `.awman/agents/` and `.awman/workflows/` to the project folder. `.awman/skills/` is created when you first [author a project skill](03-agent-sessions.md#project-skills). The TUI wizard can save a chosen `agents.default` in that config; leaving it blank uses the global default. Nothing is added to your repositories, and existing files are never overwritten. Agent Dockerfiles are added when first needed.

If a required setup file is missing or unreadable, awman says so and stops. Adding a repository or changing the primary does not change the setup source. Workflow arguments can also name files in the invoking directory; [prerequisite review resolves colliding names](05-workflows.md#selecting-workflow-inputs).

#### Project skills

A named project takes skills from its selected setup source: `<project>/.awman/skills/` with project-owned setup, or a folder of the primary repository with primary-repository setup. In the second case awman uses the first folder that exists of: `skills.setupDir`, the folders the launched agent scans for skills, then `.agents/skills`. See [which repository folder is used](03-agent-sessions.md#which-repository-folder-is-used). Only folders holding a `SKILL.md` are delivered; a missing or empty source means no project skills.

`skills.setupDir` names that folder yourself. It is relative to the primary repository root, and may go in the repository, project or global config file:

```json
{ "skills": { "setupDir": ".agents/skills" } }
```

```sh
awman config set skills.setupDir .agents/skills
```

The value must be a relative path inside the repository, with no `.`, `..` or backslashes, at most 255 bytes. It has no environment variable, and has no effect with project-owned setup or in a Default session.

Bound sibling repositories are never selected. A selected skill takes precedence over a same-named global skill; you can still request global skills with [`skill()` overlays](08-overlays.md#skillname). Name collisions [warn and never block](03-agent-sessions.md#skill-collisions-and-warnings), and awman does not hide skill folders in your repositories.

On macOS, awman reads skills from a repository by pinning each file in its data home (`~/.awman` by default), which must be on the same volume as the repository. A primary repository on another volume (for example an external drive) is refused with a message naming the file: move the repository to the data home's volume, or install the skill in the global skill library (`~/.awman/skills/`) and request it with [`skill()`](08-overlays.md#skillname). Built-in ACP agents do not support named-project launches; capable [custom ACP agents](03-agent-sessions.md#which-agents-work-in-a-project) do.

### The project-folder build context

With project-owned setup, images are built with the **project folder** as the build context:

- `Dockerfile.dev` and `.awman/Dockerfile.<agent>` are read from that folder, and `.dockerignore` files there apply.
- Repository code is **not** in the build context, so `COPY` cannot reach it. Repositories are mounted when a container runs. Install the project's tools in the image; fetch or install repository dependencies at run time.
- Symlinks that lead out of the folder are refused.

A new tab's `ready` prepares the images. On Docker and Apple Containers, `chat` and `exec prompt` build missing images and rebuild stale ones before launching, using the usual [freshness rules](11-runtimes.md#keeping-images-fresh-docker-and-apple-containers). `exec workflow` rebuilds stale images and prepares missing agent images, but needs the base image to exist already. On the builtin runtime, images come from your configured [image source](11-runtimes.md#image-sources) under the project's image names. To build or refresh them yourself, run `ready --build` or `project setup --build` in a project tab. The images are separate from your repositories' images and from other projects' images.

### Editing setup with an agent

With project-owned setup, every container in the project — chat, prompts, workflow steps, setup and teardown steps — also mounts the project folder at **`/awman/project`**. The agent is told where the setup files are, so you can simply ask, for example, "add `protoc` to the project Dockerfile". The mount is read-only under `--plan` or `--read-only-workspace`.

Edits are saved to the project folder on your machine. They never change a container that is already running, or the settings of a command in progress:

| What changed | When it takes effect |
|---|---|
| Settings in `config.json` | The next command reloads them |
| `Dockerfile.dev` or an agent Dockerfile | The next time images are prepared: the next launch rebuilds a stale image, or run `ready --build` / `project setup --build` |
| A [custom agent](15-custom-agents.md) definition or its Dockerfile | Needs your approval again before use |
| The `project` section | The project needs [approval](#editing-and-approving-a-project) before it can run again |

If the file stops being valid, the project's commands fail until you fix it. A paused workflow is offered for resume only while the project's settings and `project` section are unchanged; after a change, including one an agent made through `/awman/project`, the workflow starts again from the beginning. Every container of one workflow run uses the images its first container used: if an image is rebuilt while the workflow runs, its next step stops with "changed while this invocation was running" instead of switching images, and you rerun the workflow.

Review these edits as you would changes to a repository's `.awman/config.json`: the settings can add overlays and agent flags to later runs.

With primary-repository setup there is no `/awman/project` mount. Edit the setup files in the primary repository, at `/workspace/repos/<slug>/`.

### Refreshing the Dockerfile with an agent

With project-owned setup, an agent can write the project's Dockerfile for you from what all the repositories need. The wizard explains how to run it after creating the project. In a project tab, type:

```text
ready --refresh
```

The refresh opens the full interactive agent window in the TUI. You can type
answers and instructions just as in `chat`; resizing the window also resizes
the agent terminal. On the CLI, `awman ready --refresh` gives the agent control
of your terminal until it exits. Use `--headless` to run without interaction;
the CLI also uses headless mode when stdin is not a terminal.

You can also run the refresh on a new or existing Dockerfile through the project setup command:

```text
project setup
```

| Flag | Effect |
|---|---|
| `--audit` | Run the refresh agent without asking |
| `--no-audit` | Don't run it, and don't ask |
| `--headless` | Use unattended setup answers; with `--audit`, run the agent without interaction |
| `--build` | Build the project's images, even when the agent is not run or fails |
| `--agent <name>` | Prepare and run with this agent instead of the configured default |

With neither `--audit` nor `--no-audit`, you are asked; a run with nobody to ask declines. `init` in a project-owned project tab does the same (it skips the `aspec/` and work item questions).

When you accept:

1. awman creates the base and agent Dockerfiles if they are missing, keeping existing ones.
2. It builds images from them, so the agent has somewhere to run.
3. The agent runs with every bound repository at `/workspace/repos/<slug>` and the project folder at `/awman/project`. It is asked to check each repository's manifests, build and test commands, CI settings and tooling, then update the one base Dockerfile with pinned tools for the whole project, keep your useful customizations, and report requirements that conflict.
4. After the agent exits successfully, awman rebuilds the base image, then the selected agent's image and those of the other agent Dockerfiles in the folder. An `.awman/Dockerfile.<name>` is built only when `<name>` is an agent awman knows and trusts (a built-in agent or an approved [custom agent](15-custom-agents.md)); any other is skipped with a warning. `project setup --build` follows the same rule.

The result is one shared toolchain: every session in the project runs in an agent image built on that base image.

On the builtin runtime, enable `runtime.builtin.builder.enabled` and select a
local `apple-local` or `docker-local` image source to build these images. The
refresh uses the project's effective settings: it builds in that source's store,
imports the agent image before the audit, then rebuilds and imports the project
agent images after the audit succeeds. With the builder disabled or another
source type, preparation imports existing images from the configured source;
it cannot build the Dockerfile changes locally. The result reports that rebuilding is unavailable; it does not claim that the changed images were prepared.

The repositories are mounted read-only for the refresh agent; only the project folder at `/awman/project` is writable. If launching, the agent run or the rebuild fails, or you cancel the refresh (Ctrl-C), awman reports which, exits with an error, and keeps the project and its files so you can fix the problem and run it again. With `--build`, a refresh that did not succeed still builds every project image (a cancelled run builds nothing more). Declining launches nothing. The refresh needs an agent that [works in a project](03-agent-sessions.md#which-agents-work-in-a-project), such as Claude, Codex or Copilot.

With primary-repository setup, `ready --refresh` in the project tab also examines every bound repository and updates the selected Dockerfile in the primary repository. The primary repository is writable; the other repositories are read-only. A Default tab refresh examines only its own repository.

The refresh agent opens in the tab’s terminal, with keyboard input and resize support, on both local and daemon backends. It uses the same credential delivery as other agent sessions. The configured `runtime.dockerfile` is the target throughout setup, audit, and rebuilding. Docker and Apple Containers build directly; builtin uses its configured image source and builder. Cancelling or failing the refresh preserves existing files and reports that refresh did not complete.

### Managing projects

The owner-local `awman project` commands create, inspect, edit, approve and
delete named projects. They are available on macOS and Linux; named projects
are not supported on Windows.

```sh
# Create and inspect
awman project create Payments --repo api=/home/me/code/api --repo web=/home/me/code/web --primary api
awman project list
awman project show Payments

# Change metadata and settings together; preview first if desired
awman project edit Payments --name Billing --primary web --setup-source project --dry-run
awman project edit Payments --config-set agents.default=codex --config-unset agents.yolo

# Review an out-of-band change, then approve that reviewed revision
awman project approve Payments
awman project approve Payments --yes

# Preview deletion, then confirm it
awman project delete Payments
awman project delete Payments --yes
```

`project create` accepts repeatable `--repo [SLUG=]PATH` Git repositories and
`--directory [SLUG=]PATH` plain directories. `--primary` accepts a slug or
path. The setup source is `primary-repo` or `project`. `project edit` also
accepts `--add-repo`, `--add-directory`, `--remove-repo`, `--mount-scope
REPO=git-root|directory`, `--primary`, `--setup-source`, repeated
`--config-set KEY=VALUE`, and repeated `--config-unset KEY`. Settings are
ordinary project configuration keys; the protected `project.*` metadata is
changed only through the metadata options. `project.*` cannot be set with
`config`, `--set`, or environment variables.

Create and edit validate every resulting binding before saving. Edit applies
all requested metadata and setting changes in one save; `--dry-run` shows the
preview, affected repositories, and any problems. A stale `--revision` refuses
the whole change. Projects remain local-owner operations and are not available
through API-key or relayed authority. TUI project tabs can also edit
details and settings through their project overview.

**Settings.** Use `--project` with the project's name or folder name:

```sh
awman config show --project Payments
awman config get agents.default --project Payments
awman config set agents.default codex --project Payments
awman config unset agents.default --project Payments
```

A value that comes from the project file shows `project` as its source; `--json` also includes each project value and the setup source. Inside a project tab, name the project when you want to change it. With project-owned setup, `config set` and `config unset` without `--project` or `--global` refuse, because the repository file they would write is ignored; with primary-repository setup they write the primary repository's file. The TUI config dialog edits only global and repository files; edit a project's settings in its [project editor](#editing-project-settings-in-the-tui).

`--project` is for the local owner: it is refused for a session admitted through an API key. `config show --project` and `config get --project` need an approved project, because they read each bound repository's settings.

#### Editing project settings in the TUI

**Ctrl-E** on a project in the project strip opens its overview; **Project settings** lists the project-level settings in the config table. Every change, in any section, is staged in one draft and nothing is written until you save from **Review and save** (see [Project overview and editor](02-using-the-tui.md#project-overview-and-editor)). The table shows the project draft, the saved effective value and the layer it came from; an asterisk marks a pending change. Press **v** to check the draft and re-resolve the saved settings for the setup source and primary repository you have staged.

| Key | Action |
|---|---|
| **Up/Down**, **Home/End**, **PgUp/PgDn** | Move through the visible rows |
| **Enter** or **e** | Edit the selected setting, map member or list entry. On a map or list header it starts adding instead |
| **Ctrl+N** | On a map: add a member (name, then value). On a list: add an entry |
| **u** or **Delete** | Remove the entry, cancel a pending change, or remove the project override so the setting inherits again |
| **Alt+PgUp/PgDn** | Page through a long inspector panel |
| **v** | Check the draft |
| **Esc** | Cancel the input you are typing; with no input open, return to the overview. Staged changes are kept |

The key hints show only the actions that apply to the selected row.

**Maps** such as `workflows.dynamic.agentsToModels` and `agents.flags` appear as a header row even when no layer defines any members. Select the header and press **Ctrl+N**: type the member name and press **Enter**, then type its value and press **Enter**. Names use lowercase letters, digits, `-` and `_`, and start with a letter or digit; a custom agent name is fine even when its Dockerfile is not installed yet. Typing the name of a member the project already has edits that member. Typing a name that exists only in another layer creates an explicit project override of it. A name that collides with an existing one (names that differ only by `-` versus `_` count as the same) is refused with the reason, and the input is kept so you can correct it. Press **u** on a member to remove the project's value for it, or on the header to remove the project's whole map so it inherits again. A map the project sets replaces the inherited map as a whole, so an empty project map is still an override. Inherited members you have not overridden are shown but cannot be removed from the project.

**Model and flag values** take either a comma-separated list (`claude-opus-4-8, claude-sonnet-4-6`) or a JSON array of strings. Use the array form when an item contains a comma or begins with `-`: `["--dir", "a,b"]`. Typing `null` removes the override (as a new member's value it is refused; type `["null"]` for an item literally named `null`).

**Lists** such as `workflows.dynamic.guidance` and `overlays` appear as a header with one row per entry the project stores. Each entry is one string kept exactly as typed: commas, quotes, backslashes and Unicode are not split or altered. Edit an entry with **Enter** or **e**, append with **Ctrl+N**, and remove one with **u**. An entry that needs a line break is typed on one line with `\n`, and a literal backslash is typed `\\`; any other backslash is kept as typed, so `C:\work` needs no escaping. A blank entry is refused. Entries appear in the order the project file stores them. Lists are additive: an entry the project repeats from another layer is dropped when the layers are combined, but it keeps its place in the project's own list. Guidance is limited to 50 entries after the layers are combined and 1,000 characters per entry; a violation is reported on the setting when you check or save.

**Empty versus inherited.** For a list, an explicit empty list (`[]`) and no list at all are different stored states. Removing the last entry leaves an explicit `[]`, which does not hide inherited entries because lists are additive. To remove the project's list altogether, press **u** on the list's header. For a map, an empty project map hides inherited members; remove the header's override to inherit again.

**Object settings** (`runtime.builtin.imageSource`, `runtime.builtin.images.*`, `runtime.builtin.registries.*`, `tui.integrations.*` and other groups of nested keys) cannot be added inline. The inspector shows the file to edit, the project's `config.json`, and the JSON key inside it. Nested values that already exist remain editable one at a time. Editing the file by hand leaves the project needing approval, as described below.

**Settings that depend on setup or the process.**

- `runtime.dockerfile`: a relative path set in the project resolves from the project folder. The effective Dockerfile must be inside the setup root: the primary repository with primary-repository setup, or the project folder with project-owned setup. An absolute path inside that root is accepted, and a file that does not exist yet is allowed. A path outside the root, or through a link, is reported on the setting with the root and a suggested repair, and the save is withheld. With primary-repository setup, the primary repository's `.awman/config.json` is the better home for this setting.
- `skills.setupDir`: with primary-repository setup, a relative path uses the primary repository root. With project-owned setup the setting is ignored; a value already stored is kept and shown as ignored until you remove it.
- `tui.backend` and `tui.integrations.*`: awman reads these when it starts or the TUI connects, so selecting a project cannot switch them. They are shown with that explanation and cannot be set from the project editor, but a value already stored can be removed. Set the backend in global configuration, an environment variable or a flag.
- `workItems.*`: in both setup modes the project's work-item settings override the primary repository's. Task, environment and `--set` values stay higher. Relative `workItems.dir` and `workItems.template` paths use the primary repository root.
- A project value that a higher layer overrides (the repository file, a task, the environment or `--set`) is marked as shadowed. Additive lists are never called shadowed, because every layer contributes.

If you change the setup source or primary repository in **Project details**, the setting rows that depend on them are marked pending until you press **v**; the help beneath the table describes the saved project until then. When the settings cannot be resolved, the editor shows the problem and how to recover instead of an empty table.

#### Editing and approving a project

The project section determines which host directories can be mounted, so a
change made directly to `config.json` leaves the project needing approval and
unavailable for runs. `awman project show NAME` and `awman project approve
NAME` display the approval review: added or removed repositories, path moves,
slug or mount-scope changes, the primary repository, setup-source changes,
and any binding problems. `project approve` without `--yes` only reviews; use
`--yes` to re-authorize every repository and approve exactly the revision
shown. If the file changes before approval, the stale revision is refused.

Older projects may have a digest-only approval record with no saved binding
details. In that case awman says the previous binding details are unavailable
and lists every current repository for review; it does not invent a change
diff. Approval records a full baseline for later reviews. A project that has
never been approved is identified separately.

**Deleting** removes the project folder, including its settings and project-owned setup. It never deletes your repositories or [context directories](08-overlays.md#contextproject-and-repository-context-in-a-project). Deletion is refused while a `chat`, `exec prompt`, `exec workflow` or `project setup` refresh run is using the project; with a writable project folder, settings changes are refused too until that run ends. A TUI workspace that already listed the project may show it as unavailable; press **x** in its empty view to close it from that workspace without deleting any files.

The `.locks` folder inside `projects/` is normal awman state. If an older failed deletion left `.deleted-*` folders there, inspect them for setup files you want to keep before removing them. They are not listed as projects.

If awman stops unexpectedly during a project run, it may leave a use marker.
On Docker and builtin, awman checks for project containers or VMs before clearing a marker it can
prove is abandoned. Reconciliation runs at startup, during owner `project`
commands, and when the owner's TUI project editor opens, previews or saves; a
marker is retained while a project container may still be running, and while a
running awman workspace still has the session open as a tab. The check is made
against the same runtime that started the run: after you switch runtime,
Docker context, `DOCKER_HOST` or builtin state directory, switch back to clear the marker. If the runtime
cannot prove that no project container remains, the project stays protected
and the operation reports that it is still in use. API-key callers
never clear markers; recover from the owner's shell. Builtin checks its sandbox catalog,
including stopped VMs, in the state directory used by the run. Its image source and
builder settings do not affect this check. Apple Containers does not currently provide
this recovery inspection, so a stale marker there may continue to block project changes.
The editor reports whether a session, a remaining container or an unavailable runtime
is preventing recovery. Do not delete lease records by
hand while a project may still be running.

### Fixing project creation and editing problems

Creation checks and **Review and save** identify the affected field and give a
next step. A refused save keeps your draft. In the creation wizard, use
**Shift+Tab** to return to earlier fields and **v** on the review page to check
again. In the editor, **Esc** returns to the sections; fix the field and reopen
**Review and save**. **PgUp/PgDn** scroll long problems and recovery instructions.

| Problem | What to do |
|---|---|
| Duplicate name or repository slug | Choose a different name or slug. Slugs must be unique within the project, ignoring case. |
| Missing or inaccessible repository | Check that the checkout exists on the machine running awman and that your account can access it. Restore it or correct the binding. |
| Overlapping repositories | Keep one binding for a directory and its children. Separate worktrees of the same Git repository also cannot be bound together. |
| Invalid project setting | Follow the field's format help, or unset its project override to inherit a value. Global-only settings must be changed in global configuration. |
| Project changed while editing | Your draft, including staged map members and list entries, is kept and the table shows the latest saved values. Press **r** in **Review and save** to recheck the draft against it, then save again. |
| Approval required | The local owner reviews the bindings and setup source before approving. Missing or changed paths must be repaired before approval. |
| Previous container or VM remains | Finish or cancel its run. For stopped resources, review `awman clean --dry-run`, then run `awman clean` and confirm only after checking the list. Then retry the save. |
| Runtime cannot be inspected | Restore access to the runtime that started the run, including its Docker daemon or builtin state directory. An idle tab alone is not evidence that an old VM is gone. |
| Refresh or image build failed after creation | The project is kept. Fix the reported launch or build error; use `ready --refresh` in its tab to retry the refresh, or `ready` to retry preparation without requesting another refresh. |

---

## Work item sources

`workItems.source` selects what a bare `--work-item` value means and where
`awman new spec` creates a work item. It is a repository setting, so teams can
choose a default in `.awman/config.json`; the built-in default is `local`.

| Value | Bare reference and creation target |
|---|---|
| `local` | A number selects a file in `workItems.dir`; `new spec` creates a local file. |
| `github` | A number selects an issue in `workItems.github.repository`, or GitHub `origin` when unset; `new spec` creates an issue there. |
| `linear` | A Linear identifier such as `ENG-123` or an issue UUID selects that issue; `new spec` creates an issue in the configured Linear team. A bare number such as `42` is invalid. |
| `http:<name>` | A value selects an item from the named HTTP provider; `new spec` creates an item there. |

Explicit references select their source regardless of the default. Examples
include `local:42`, a local Markdown path, `github:42`, `owner/repo#42`, a
GitHub issue URL, `linear:ENG-123`, a Linear issue URL such as
`https://linear.app/acme/issue/ENG-123`, `http:team:ABC-42`, or a URL under a
configured HTTP provider. A bare value follows exactly the configured source;
awman never probes other sources or falls back when resolution fails. With a
Linear default, `42` is rejected: use `ENG-42` (the Linear identifier) or an
explicit `linear:` reference. References are resolved deterministically against
one source, so an item missing there is an error even if another provider has a
matching number.

With the `local` default, legacy labels such as `ENG-123` select local work item
`0123` using their digits. Use `linear:ENG-123` to select the Linear issue
regardless of the receiving process's default.

In a named project's `exec workflow`, a reference such as `42` is searched in
each bound repository's work-item source. The primary uses the resolved directory
described above, including the project override; siblings use their own directories.
With project-owned setup, the project's effective source is searched as well,
and a local file shared with the primary appears once. This
multi-source lookup is specific to workflows in named projects; other commands
and the Default project continue to resolve a bare reference using one
effective source. If several sources contain a match, an interactive workflow
asks you to choose and shows each candidate's source, kind, identity, title
and selecting reference. Headless, JSON, API and prerequisite-check runs return
`work_item_ambiguous` with those same candidate rows. Use an explicit
reference to select one source, for example:

```sh
awman exec workflow workflow.toml --work-item repo:web:local:42
awman exec workflow workflow.toml --work-item project:local:42
awman exec workflow workflow.toml --work-item example/web#42
```

`repo:<slug>:<ref>` restricts lookup to one bound repository;
`project:<ref>` selects the project's effective source in either setup mode.
`<ref>` can be a local, GitHub, Linear, HTTP-provider,
URL or path form supported by `--work-item`. `local:42` and `github:42` select
the source kind but still search all applicable repositories. A missing item
is reported as `work_item_not_found`. If a source cannot be checked, workflow
prerequisite review shows the failure and lets you explicitly select a verified
match. Unattended runs require an exact reference. See [Workflows: selecting a work item](05-workflows.md#selecting-a-work-item)
for candidate and error examples.

All work-item commands use these rules, including `edit spec` and `new spec`
references. Sibling lookups use their own `workItems.source`, `workItems.dir`
and `workItems.github.repository` over global defaults. Relative sibling paths
use that sibling's root. Repository-scoped paths such as
`repo:web:./requests/0042-fix.md` always start at the named repository root.

### A project's own GitHub issues repository

GitHub numbers use the primary repository's `origin` by default. To use a
different issues repository, set `workItems.github.repository` to `owner/repo`:

```json
{ "workItems": { "source": "github", "github": { "repository": "acme/tracker" } } }
```

This setting follows the same inheritance rule as other work-item settings,
in either setup mode. `project:#42` and `awman new spec` use the selected
repository. Siblings use their own setting or origin; exact references such
as `owner/repo#42` resolve as written. Linear identifiers name their team,
and HTTP providers are defined in global config.

Workflow files can also limit which project repositories an individual step,
setup entry or teardown entry can mount with `repos = ["api", "web"]` (TOML)
or `repos: [api, web]` (YAML). Omit `repos` to mount all bound repositories.
See [Workflows in a project](05-workflows.md#workflows-in-a-project) for
selection rules and validation errors.

### Linear settings and access

Choose Linear as the repository's default and configure the team UUID used for
new issues:

```json
{"workItems":{"source":"linear","linear":{"teamId":"<team-uuid>"}}}
```

The same settings can be applied through the config command:

```sh
awman config set workItems.source linear
awman config set workItems.linear.teamId <team-uuid>
```

`teamId` is a Linear team UUID, not a team key such as `ENG`. Reads of existing
issues need a Linear personal API key, but do not require a creation team.
If you do set `teamId`, it must be a UUID: an invalid value fails configuration
loading for every command, including local and GitHub work. Remove or correct
the value before continuing.
Creating a Linear issue also requires `workItems.linear.teamId`; awman checks
that the team is accessible before it starts authoring. The key needs access to
read the selected issue and create or update issues in the chosen team. Set the
key in the environment of the process that performs the work:

```sh
export LINEAR_API_KEY=...
```

For local CLI or TUI use, set it on the host before starting awman. For daemon,
worker, or remote execution, set it in the environment of the receiving server
before that service starts (and restart the service after changing its
environment). A key set only on a remote client is not sent to the server.
`LINEAR_API_KEY` is used by awman to contact Linear and is not forwarded into
the agent container. If you independently authorize the same variable through
an agent environment overlay, that separate grant can make it available to the
agent.

Linear issue references can be an identifier (`linear:ENG-123`), an issue UUID
(`linear:<issue-uuid>`), a bare identifier or UUID when Linear is the
configured source, or a Linear issue URL. A URL may include the workspace slug, for
example `https://linear.app/acme/issue/ENG-123`; its workspace must match the
workspace accessible to the configured API key. Explicit references always
select Linear even if another source is configured. See [Linear work items](10-github-integration.md#linear-work-items).

HTTP provider definitions are trusted machine configuration and belong only
in the global file (`$AWMAN_HOME/config.json`):

```json
{
  "workItems": {
    "providers": {
      "team": {
        "baseUrl": "https://tracker.example.com/api/work-items",
        "tokenEnv": "TEAM_TRACKER_TOKEN"
      }
    }
  }
}
```

`baseUrl` must use HTTPS. Plain HTTP is accepted only for a literal loopback
address or `localhost`, such as a local development service. `tokenEnv` names
an environment variable that contains the provider token. Keep the token out
of configuration files. Provider definitions are global-only because a
repository config is part of the checkout and may be untrusted: it must not
be able to choose a host to receive a user's token. Repository config may set
`workItems.source` to select a provider that the user has trusted globally,
but it cannot define or override that provider. Provider settings also cannot
be changed through environment variables or `--set`.

For GitHub, `workItems.source = "github"` uses `workItems.github.repository`, or `origin` when unset, for bare numbers;
explicit `github:<N>`, `owner/repo#N`, and issue URLs can point elsewhere.
Authenticate with `gh auth login` or `GITHUB_TOKEN`. For usage and publishing
behavior, see [GitHub and Linear Work Items](10-github-integration.md).

---

## Branch and worktree names

When awman creates a branch and a worktree for you, it names them after the work. The names are readable: a work item's identifier and title (`awman/ENG-123-some-issue-name`), otherwise the workflow file's name, otherwise a plain word such as `work-item`, `workflow` or `session`. They never contain a UUID, run ID, hash or the project's name. Three ordinary settings control the shape. They are valid in the global file, a named project's file and a repository file, with the [usual precedence](#precedence-and-merge-rules), and there are no dedicated flags.

| Key | Default | Values |
|---|---|---|
| `worktree.naming.prefix` | `awman` | Text. Empty means no prefix and no prefix separator. |
| `worktree.naming.prefixSeparator` | `/` | `/`, `.`, `-` or `_` |
| `worktree.naming.partSeparator` | `-` | `-`, `_` or `.`. Joins the title words and the numeric suffix (`-2`, `-3`) that is added when a name is taken. |

For a work item `ENG-123` titled "Some issue name", the same settings give:

| Prefix | Prefix separator | Part separator | Branch name |
|---|---|---|---|
| `connor` | `.` | `-` | `connor.ENG-123-some-issue-name` |
| `connor` | `/` | `_` | `connor/ENG-123_some_issue_name` |

```sh
awman config set worktree.naming.prefix connor
awman config set worktree.naming.prefixSeparator . --global
awman config set worktree.naming.partSeparator _ --repo
```

- **Enter the prefix and its separator separately.** Set the prefix to `connor` and the separator to `/`, not a prefix of `connor/`. A prefix that ends in `/`, `.`, `-` or `_`, or that cannot form a valid Git branch (for example one with a space), is refused before anything is created. The message names the key and the layer, such as the global file or a project, that supplied the value. awman never repairs it and never falls back to `awman`.
- **Empty is a value; unset is not.** `awman config set worktree.naming.prefix ""` means "no prefix" and wins over a global `connor`. `awman config unset worktree.naming.prefix` removes the value from that layer, so the next layer down (or the default `awman`) applies again. The prefix separator is ignored when the prefix is empty.
- **Precedence and provenance** work as for every other key: `--set`, then the environment (`AWMAN_WORKTREE_NAMING_PREFIX`, `AWMAN_WORKTREE_NAMING_PREFIX_SEPARATOR`, `AWMAN_WORKTREE_NAMING_PART_SEPARATOR`), then repo, project and global files. Each of the three keys is resolved on its own, so a repository can set only the prefix and inherit the separators. `awman config get worktree.naming.prefix` shows every layer and which one supplied the effective value. In a named project the [setup source](#precedence-in-a-named-project) decides which repository file counts: the primary repository's file, or none with project-owned setup. Other bound repositories' files are never consulted, so every repository in a project is suggested the same name.
- **The worktree folder.** A `/` in the branch is never a nested folder. With `connor` and `/`, the branch `connor/ENG-123-fix` is checked out in a folder named `connor-ENG-123-fix` (with a `_` part separator, `connor_ENG-123_fix`). Only that final folder follows the naming settings: its parent under `~/.awman/worktrees/` keeps its internal repository name and hash.
- **Changes apply to new names.** Changing a setting never renames existing branches or worktrees, and a run that already has a branch and worktree keeps them. See [Resuming](05-workflows.md#resuming).

Before awman creates anything in an interactive run, you see the names it plans and can edit them; see [Branch and worktree names in workflows](05-workflows.md#branch-and-worktree-names).

## Managing config from the terminal

```sh
awman config                                  # same as `config show`
awman config show [--json]                    # every key: global, repo, effective value, source, type
awman config get <key> [--json]               # one key, all scopes, and where the effective value comes from
awman config set <key> <value>                # write to the file the key's scope selects
awman config set <key> <value> --global       # force the global file
awman config set <key> <value> --repo         # force this repository's file
awman config set <key> <value> --task <name>  # a squad task's file (task-scope keys only)
awman config set <key> <value> --project <name>  # a named project's file
awman config unset <key> [--global|--repo|--task <name>|--project <name>]
```

- `show` prints one row per key in a fixed order. `Source` names the layer that won: `default`, `global`, `project`, `repo`, `task`, `env` or `set`. `--task <name>` adds the task column. `--project <name>` reads a [named project's](#managing-projects) configuration. A note at the end says which runtimes are experimental.
- `config set` picks the file by scope: a `global` key goes to the global file; a `repo` or `task` key goes to the repository file inside a Git repository and to the global file outside one. `--global`, `--repo` and `--task <name>` force a file. `--repo` outside a repository, and `--task` for a key that isn't task scope, are errors that name the files the key may live in. The command prints `wrote <path>`.
- Values are parsed by the key's type: lists are comma-separated (`a,b,c`), maps are `k=v,k2=v2`, durations look like `500ms`, `30s`, `15m`, `2h`, and sizes look like `512MiB` or `4GiB`. A value that doesn't parse is rejected before anything is written.
- Registry hosts and image tags are map names that may contain dots (`runtime.builtin.registries.ghcr.io`): everything after the map's prefix is one name, so `get`, `set` and `unset` address it as written. Once a named entry such as `workServers.prod` exists, `show` and `get` report the table default for each of its missing settings (source `default`).
- Map entries are addressed by name: `awman config set workServers.ci.url https://…`, `awman config set remote.targets.prod.apiKey …`. `config unset workServers.ci` removes the whole entry; `config unset workServers.ci.url` removes one field.
- Object-valued keys (`runtime.builtin.imageSource`, `runtime.builtin.images.*`, `runtime.builtin.registries.*`, `tui.integrations.*`) and per-agent `agents.flags.*` lists that begin with `-` are edited in the JSON file; `config set` says so. The [TUI project editor](#editing-project-settings-in-the-tui) accepts a JSON array for `agents.flags.*`, including items that begin with `-`.
- Sensitive values (`remote.targets.*.apiKey`) are masked in `show`, `get` and `set` output as `••••` plus the last four characters; the stored value is unchanged.
- Unknown keys list their siblings, and an old key name suggests its replacement.

### `--set` and derived environment variables

`--set` works on any command, anywhere on the line, and beats config files and environment variables for that one invocation:

```sh
awman exec workflow wf.toml --set workflows.maxConcurrentSteps=2
awman chat --agent cline --set agents.launchMode=acp
awman --set agents.stuckTimeout=2m --set overlays=env(MY_TOKEN) chat
```

An unknown key, or a value of the wrong type, is a usage error before the command starts. Error messages name the key and the expected type, never the rejected value of a sensitive key such as `remote.targets.<name>.apiKey`. A `--set` that would leave two map names differing only by `-` versus `_` (`in-fact` and `in_fact`) is refused, as is the same clash between two config layers. `remote.*` settings given with `--set` configure the invoking process only; `--remote` never sends them to the server. In the TUI's command box, `--set` applies to that command only. API clients that submit commands pass `--set` in `args`.

Every key with an **Env** entry in the table has an environment variable derived from its path: `AWMAN_` plus the path in SCREAMING_SNAKE_CASE. Dots and capital-letter boundaries become underscores (`agents.stuckTimeout` → `AWMAN_AGENTS_STUCK_TIMEOUT`, `daemon.features.worker.push.workDirs.allow` → `AWMAN_DAEMON_FEATURES_WORKER_PUSH_WORK_DIRS_ALLOW`). For a named map entry the name is upper-cased with `-` turned into `_`: `AWMAN_REMOTE_TARGETS_PROD_API_KEY`, `AWMAN_AGENTS_FLAGS_CLAUDE`. Lists are comma-separated, like `config set`. An empty variable counts as unset, a value that doesn't parse is an error naming the variable, and an `AWMAN_*` variable that matches no key is ignored with a logged warning — so check `awman config show` if a variable seems to have no effect.

When a daemon is started as a background service (`systemd --user` on Linux, `launchd` on macOS), awman forwards every `AWMAN_*` config variable present at launch, plus `PATH`, `HOME`, `RUST_LOG`, `XDG_CONFIG_HOME` and `XDG_DATA_HOME`, so the service resolves the same configuration as the process that started it. Bearer keys are never forwarded this way.

---

## Process variables that are not config

These variables select where awman lives or switch behavior at the process level. They are not config keys, are not derived from the table, and have no `--set` form.

| Variable | Purpose |
|---|---|
| `AWMAN_HOME` | Relocate the entire awman home — config file and all data — to one directory. Overrides the XDG variables |
| `XDG_CONFIG_HOME`, `XDG_DATA_HOME` | When `AWMAN_HOME` is unset: config goes to `$XDG_CONFIG_HOME/awman/`, data to `$XDG_DATA_HOME/awman/` |
| `HOME`, `SHELL`, `PATH`, `RUST_LOG` | Read as usual |
| `AWMAN_REMOTE_SESSION` | Sticky session ID for `remote exec` commands; beaten by `--session` |
| `GITHUB_TOKEN`, `GIT_SSH`, `GIT_SSH_COMMAND` | Read when workflow prerequisites offer a host credential |
| `DOCKER_HOST`, `DOCKER_TLS_VERIFY`, `DOCKER_CERT_PATH` | Read by Docker, and by the builtin runtime when importing from a `docker-local` source that sets no `host` |
| `HTTPS_PROXY`, `HTTP_PROXY`, `ALL_PROXY`, `NO_PROXY` | Honored when the builtin runtime pulls from a `registry` source |
| `MSB_PATH`, `MSB_LIBKRUNFW_PATH`, `MSB_AGENTD_PATH`, `MSB_HOME`, `MSB_BACKEND`, `MSB_CONFIG_PATH`, `MSB_PROFILE`, `MSB_CACHE_DIR`, `MSB_SANDBOXES_DIR`, `MSB_VOLUMES_DIR`, `MSB_SNAPSHOTS_DIR`, `MSB_LOGS_DIR`, `MSB_SECRETS_DIR` | Refused when set while starting the builtin runtime; unset them before launching builtin sessions |
| `AWMAN_TEST_ISOLATION` | Set to `1` (or `true`, `yes`, `on`) to keep awman off your per-user OS resources: keychain reads and writes stay inside the awman process, the TUI's copy actions go to an in-process buffer, daemons start as plain background processes, and downloads from the internet fail as if offline. Intended for test runs; `make test` sets it |
| `AWMAN_TEST_DOCKER`, `AWMAN_TEST_APPLE_CONTAINER`, `AWMAN_TEST_SBX`, `AWMAN_TEST_BUILTIN`, `AWMAN_TEST_YOLO_COUNTDOWN_MS` | Test-run switches that only matter under `AWMAN_TEST_ISOLATION`; ignored in every normal run |

`AWMAN_GIT_TOKEN` is something awman sets *inside* agent containers, not a variable you set on the host.

### Where awman keeps its files

Everything lives under one home directory:

| Priority | Variable | Config goes to | Data goes to |
|---|---|---|---|
| 1 | `AWMAN_HOME` | `$AWMAN_HOME/` | `$AWMAN_HOME/` |
| 2 | `XDG_CONFIG_HOME` / `XDG_DATA_HOME` | `$XDG_CONFIG_HOME/awman/` | `$XDG_DATA_HOME/awman/` |
| 3 | (none set) | `~/.awman/` | `~/.awman/` |

```text
$AWMAN_HOME/
  config.json                      global config
  projects/<folder>/               named projects (under the config home)
  context/                         context directories, including context/project/<id>/
  project-approvals.json           which project definitions are approved
  project-instance-state/          each instance's selected project
  data/awman.db                    sessions, commands, runs and squad tasks
  data/repos/<repo-hash>/          per-repository agent profiles
  daemon/                          Daemon log, named API key hashes, TLS material, sessions
  squad/                           squad storage: task workspaces and config, builds, logs
  attach/                          attach sockets
  builtin/                         default runtime.builtin.stateDir
  prerequisite-grants.json         remembered workflow credential choices
  workflows/  skills/  worktrees/  agents/  logs/ …
```

- `AWMAN_HOME` overrides everything; the XDG variables are then ignored.
- The XDG variables are independent — if only one is set, the other falls back to `~/.awman/`. An empty XDG variable counts as unset.
- awman does **not** move existing data when you change these variables; move the directory yourself if needed.
- Your approvals of [custom agent](15-custom-agents.md) definitions are recorded in `<home>/trusted-agents.json`, and global agent definitions live in `<home>/agents/<name>.toml`; both follow the relocated home.

---

## Workflow prerequisites

Workflow prerequisite policy lives under `workflows.prerequisites.*`. It controls checks for commit identity, SSH pushes, and GitHub tokens used by workflow teardown steps. Use these exact names and casing:

```json
{
  "workflows": {
    "prerequisites": {
      "preflight": "warn",
      "unresolved": "fail",
      "gitIdentity": { "use": "ask", "name": "Workflow Bot", "email": "bot@example.com" },
      "ssh": { "use": "ask", "key": "~/.ssh/id_ed25519" },
      "githubToken": {
        "use": "ask",
        "envVars": ["GH_TOKEN", "GITHUB_TOKEN"],
        "acquire": {
          "argv": ["op", "read", "op://Engineering/GitHub/token"],
          "timeout": "30s",
          "refresh": "before_teardown"
        },
        "verify": true
      },
      "allowApiClientGrants": false
    }
  }
}
```

All keys are optional. `preflight` is `warn` (the default) or `off`; `off` skips probes and does not grant credentials, and repository config cannot turn checks off. `unresolved` is `warn` or `fail`; repository config cannot relax a global `fail`. `fail` stops when a requirement remains missing or needs consent. Each credential's `use` is `ask`, `allow`, or `deny`. `gitIdentity.name` and `email` set a fixed identity; otherwise a granted host identity is used only for that workflow run. A fixed identity with `use` set to `allow` is also given to `chat` and `exec prompt` sessions (as `GIT_AUTHOR_*` and `GIT_COMMITTER_*` environment variables, which take precedence over the repository's `user.name` and `user.email`); a read-only session does not receive it. An SSH `key` is a suggested key path, not permission to mount it. SSH key use still requires an interactive choice, an explicit `--prerequisite-ssh` flag, or an allowed global policy.

`githubToken.envVars` lists host environment variables awman may offer; the defaults are `GH_TOKEN` and `GITHUB_TOKEN`. A repo may only narrow that list to names already allowed globally. `verify` enables best-effort token checking and a repository cannot turn global verification off. `acquire.argv` is an argument array, not a shell command string. It runs on the host when selected by an interactive user or allowed by policy. A repo-supplied acquisition command requires approval for its exact argument list and resolved executable; changing the command requires approval again. `acquire.timeout` defaults to `30s` (maximum `5m`). `acquire.refresh` is `start` (default) or `before_teardown`; the latter lets an already-granted acquisition command refresh a token before teardown. `acquire` is global-scope: it cannot be set in a repository file.

Repository config cannot grant access to host credentials. It can ask or deny, narrow globally allowed settings, provide a fixed Git identity, and suggest an SSH key. Put broad grants in the global file or choose them when prompted. `allowApiClientGrants` is global-only; when false, API callers cannot use prerequisite flags to grant credentials beyond the configured policy.

Remembered SSH and token choices are stored as decisions in the data home at `prerequisite-grants.json` (`$AWMAN_HOME/prerequisite-grants.json`, `$XDG_DATA_HOME/awman/prerequisite-grants.json`, or `~/.awman/prerequisite-grants.json`). awman shows the exact path after you choose "remember for this repo". The file does not contain credentials. A remembered choice applies only to its repository, remote, and credential type. Each remembered choice has a `grant_…` ID. Review or remove them with the daemon API:

```sh
awman daemon api grants.list
awman daemon api grants.delete id=grant_0123456789abcdef0123456789abcdef
awman daemon api grants.delete all
```

See [API and remote mode](09-api-and-remote-mode.md#awman-daemon-api).

| Key (`workflows.prerequisites.` prefix) | Default | Where it may be set |
|---|---|---|
| `preflight` | `warn` | Global or repo; repo cannot set `off` |
| `unresolved` | Headless static workflows: `fail`; interactive, dynamic, squad: `warn` | Global or repo; repo may only set `fail` |
| `gitIdentity.use`, `.name`, `.email` | `ask`, unset, unset | Global or repo; a fixed repo identity is non-secret |
| `ssh.use`, `.key` | `ask`, unset | Global or repo; a repo key is only a suggestion and a repo cannot grant `allow` |
| `githubToken.use`, `.envVars`, `.verify` | `ask`, `["GH_TOKEN","GITHUB_TOKEN"]`, `true` | Global or repo; repo may only narrow |
| `githubToken.acquire.*` | unset, `30s`, `start` | Global only |
| `allowApiClientGrants` | `false` | Global only |

Squad evaluations resolve `workflows.prerequisites` through the same chain as everything else — global, then the repo, then the task file. A task's own decisions override only the credentials it explicitly chooses, and `--prerequisite-token acquire` keeps the trusted global acquisition command.

## Squad feature configuration

Squad settings are ordinary keys: the daemon's behavior lives under `daemon.features.squad.*`, and the agents, models, leader and guidance used for task evaluations are the same `workflows.dynamic.*` keys that govern [dynamic workflows](06-dynamic-workflows.md#configuring-dynamic-workflows). Task-specific workspace, interval, and overlay choices are set with `awman squad add`; see [Squad](12-squad.md). Worker and squad run together as features of the same daemon; see [The daemon](16-daemon.md).

| Key | Default | Meaning |
|---|---|---|
| `daemon.features.squad.enabled` | `false` | Whether the daemon runs the squad feature |
| `daemon.features.squad.maxConcurrentEvaluations` | `2` | Maximum number of task evaluations running at once |
| `daemon.features.squad.maxConcurrentJobs` | `1` | Maximum number of task runs executing at once |
| `daemon.features.squad.envPersistence` | `keychain` | Where the daemon persists the values it holds for `env()` overlays across an OS-initiated restart (launchd/systemd). `none` opts out entirely: nothing is persisted anywhere. See [Squad: Task environment values](12-squad.md#task-environment-values) |
| `workflows.dynamic.agentsToModels.<agent>` | unset | Models available for each agent; every map key must be a valid agent name |
| `workflows.dynamic.defaultLeader` | unset | Default agent and model (`agent::model`) for evaluations when a task does not specify them |
| `workflows.dynamic.guidance` | unset | Instructions added to every task evaluation and generated workflow |

Configuration is rejected when a concurrency value is zero; an `agentsToModels` entry has no models or contains an empty model name; `defaultLeader` is not exactly two non-empty components in `agent::model` form, has surrounding whitespace in either component, or uses an invalid agent name; or `guidance` has an empty or whitespace-only entry. A `guidance` list may contain at most 50 entries after merging, and each entry is limited to 1,000 characters. Agent names use ASCII letters, digits, `-`, and `_`, and are 1–64 characters long.

`daemon.features.squad.envPersistence` describes the daemon process itself, not any one task, so it is global scope and a task file cannot override it. If the keychain is configured but unusable on this machine (no keychain backend, a missing `secret-tool`, a locked collection, or a probe that fails or times out), the daemon falls back to persisting nothing for that run rather than failing to start — `awman daemon status` and `awman squad env` report the fallback and the reason as `persistence: unavailable(<reason>)`. An explicit `none` is never probed for and never produces that fallback message, because it's a deliberate choice rather than a degradation.

### Per-task squad settings

A squad task can carry its own config file, beside its durable workspace:

```text
<AWMAN_HOME>/squad/tasks/<name>/config.json
```

It is a normal config file that may hold **task-scope** keys only (`workflows.*`, `overlays`, `agents.default`, `agents.flags.*`, `agents.yolo.disallowedTools`, `agents.stuckTimeout`, `agents.launchMode`):

```json
{ "workflows": { "dynamic": { "agentsToModels": { "claude": ["claude-opus-4-8"] } } } }
```

A key the task sets wins for that task. The leader, agents and models it omits come from the `.awman/config.json` of the repository or directory the task runs in, then the global file. `workflows.dynamic.guidance` is read from the global file and the task file only, the task's entries added to the global ones, so a task can narrow its agent pool while keeping the standing `guidance` every task gets; a repository file's guidance does not reach squad runs. Edit the task's file with `awman config set <key> <value> --task <name>`: it always wins for that task, whereas a plain `awman config set` inside a repository writes that repository's file. Daemon-wide keys such as `daemon.features.squad.maxConcurrentEvaluations` and `envPersistence` are rejected in a task file.

awman writes the file for you when you answer the agent and model questions during `awman squad add` — see [Choosing a task's agents and models](12-squad.md#choosing-a-tasks-agents-and-models). Edits take effect on the daemon's next scheduling tick. A task file that does not parse fails that one task's next run with an error naming the file, rather than being silently ignored.

---

## Common recipes

### Set the default agent

```sh
awman config set agents.default cursor --global   # for all projects
awman config set agents.default codex             # for this repo only
```

Valid agents: `claude`, `codex`, `opencode`, `opencode-v2`, `cursor`, `cline`, `copilot`, `antigravity`, [`aw`](03-agent-sessions.md#aw-agent-wasm), or the name of a [custom agent](15-custom-agents.md). Custom definitions are TOML files:

| Path | Scope |
|---|---|
| `<git_root>/.awman/agents/<name>.toml` | This repo (wins over a global definition of the same name) |
| `<AWMAN_HOME>/agents/<name>.toml` | Every repo |

Agent versions are selected by your agent Dockerfiles, not an awman version allowlist. Upgrade or pin a build in `.awman/Dockerfile.<agent>` and rebuild with `awman ready --build`. Only the OpenCode major is checked for adapter compatibility.

Custom agent definitions may select which host settings awman copies with
`[settings].host_paths`. The field requires `settings.host_dir`; it accepts at
most 64 literal, normalized relative paths, each at most 1024 bytes. Paths
cannot be empty, absolute or drive-prefixed, contain `.` or `..` components, backslashes,
control or bidirectional-formatting characters, or overlap or duplicate
another entry. Selected paths are checked against the host settings deny-list
and the normal file, size and entry limits still apply. Omit the field to copy
the whole settings directory, or use `host_paths = []` to copy nothing. See
[Custom agent settings](15-custom-agents.md#settings) for examples and the
complete validation rules.

`opencode` selects OpenCode 1.x and `opencode-v2` selects OpenCode 2.x; they are independent agents (see [OpenCode 1.x and 2.x](03-agent-sessions.md#opencode-1x-and-2x)). `cursor` needs `CURSOR_API_KEY` delivered through `env()` (see [Cursor authentication](03-agent-sessions.md#cursor-authentication)).

`gemini` is no longer a built-in agent. If `agents.default` is `"gemini"` and no custom agent named `gemini` exists, awman refuses to run and names the two ways forward: the built-in `antigravity` agent, or a [custom Gemini agent](15-custom-agents.md#example-gemini-cli). It does not change your setting for you. See [Gemini is no longer built in](03-agent-sessions.md#gemini-is-no-longer-built-in) for the scope of Google's consumer-account deprecation.

A repo-scope write accepts custom agents defined in the repo or globally; a `--global` write accepts only globally defined ones. Anything else is rejected at write time with the list of valid agents.

### Host settings limits

awman copies an agent's selected host settings into each session, up to a byte limit and an entry limit per settings directory, and refuses a partial copy. Defaults are `128MiB` and `5000`. See [When host settings are too large](03-agent-sessions.md#when-host-settings-are-too-large) for the launch-time recovery.

```json
{
  "agents": {
    "hostSettings": {
      "maxBytes": "256MiB",
      "maxEntries": 8000,
      "overrides": {
        "claude": { "exclude": [".claude/plugins/cache"] },
        "codex":  { "maxBytes": "512MiB" },
        "pi":     { "exclude": [".pi/agent/cache"] }
      }
    }
  }
}
```

- **Units.** `maxBytes` is a size with a binary unit, from `1KiB` to `64GiB`. `maxEntries` is a whole number from 1 to 1,000,000. The common values apply to every agent; `overrides.<agent>.maxBytes` and `.maxEntries` replace them for that agent only, where `<agent>` is the name used with `--agent`, built-in or custom. Setting one agent never changes another, or that agent's other values.
- **Where they can live.** The global file, the project file, the repo file, the environment (`AWMAN_AGENTS_HOST_SETTINGS_OVERRIDES_CLAUDE_EXCLUDE`) and `--set` all work, with the normal [precedence](#precedence-and-merge-rules). A squad task file refuses them. In a [named project with project-owned setup](#precedence-in-a-named-project) the repo file is left out, so a limit or exclusion written in the repository does not apply there; save it in the project or global file instead. A default session has no project level.
- **Exclusions.** `exclude` lists HOME-relative literal paths such as `.claude/plugins/cache`. An entry names a file, or a folder and everything in it. No patterns, `.` or `..`, absolute paths, backslashes, control characters or commas are accepted; no entry may repeat or contain another; at most 64. Every entry must be inside one of the launched agent's settings directories, or the launch is refused naming the entry, the key and its layer. A path that does not exist has no effect until it does. On `--set`, in the environment and in `config set`, separate entries with commas.
- **A list replaces; it never merges.** The highest layer that sets `exclude` supplies the whole list. An empty list clears lower lists: `--set agents.hostSettings.overrides.claude.exclude=` on the command line, or `"exclude": []` in a file. `config unset` makes that layer inherit again.
- **Only listed paths are left out.** An exclusion never deletes host files and never removes a required launch-policy check. Excluding plugins, policy or auth files can change what the agent can do and which restrictions apply inside the session.
- **Antigravity setup state.** Excluding `.gemini/antigravity-cli/cache/onboarding.json`, or one of its folders (`.gemini/antigravity-cli/cache`, `.gemini/antigravity-cli`, `.gemini`), keeps Antigravity's first-run setup record out of the session. awman never restores it. A launch that supplies a task then stops with `antigravity_setup_required` when setup is known to be incomplete; see [First-run setup](03-agent-sessions.md#first-run-setup-theme-and-data-use).
- `awman config show` and `awman config get` report each value with its layer. A launch that applies exclusions prints one `Info` line naming the agent and the number of paths.

Larger limits cost launch time and temporary disk space on every launch of the agent, and a saved value applies to every launch in its scope: global to all repositories, repo to that repository, project to that project.

```sh
# One launch only
awman chat --agent claude --set agents.hostSettings.overrides.claude.exclude=.claude/plugins/cache

# Save for this repository
awman config set agents.hostSettings.overrides.claude.exclude .claude/plugins/cache

# Clear lower exclusions for one agent
awman config set agents.hostSettings.overrides.claude.exclude ''
```

### Workspace exclusions

`workspace.excludedDirs` and `workspace.excludedFiles` keep chosen paths of the mounted checkout out of an agent's view, so the agent can create its own copy inside the container. The typical use is `node_modules`: the agent runs `npm ci` for the container's operating system and architecture, and your host's `node_modules` is neither read nor changed. Both keys are lists of strings that default to `[]`, and either can live in the global file, the repo file or the project file.

```json
{
  "workspace": {
    "excludedDirs": ["app/node_modules"],
    "excludedFiles": ["app/local.override.json"]
  }
}
```

> **Runtime support.** A launch with any applicable exclusion is refused before anything starts unless the selected runtime can enforce it. In this release no runtime is yet qualified to enforce them, so such a launch stops with an error naming the runtime, the path and the reason. See [Workspace exclusions by runtime](11-runtimes.md#workspace-exclusions-by-runtime). The keys are accepted and validated today, and a launch with no applicable rule is unchanged.

- **Paths are relative to the mount.** Each entry is a literal path relative to the root of the mount, not to your working directory or the guest working directory. In a normal session `app/node_modules` is `/workspace/app/node_modules`, even when you start awman from a subdirectory or a worktree. In a [named project](#projects) the same entry is `/workspace/repos/<repo>/app/node_modules` in each repository it applies to. Spaces inside names are fine. Empty entries (including the empty item in `a,,b`), absolute paths, `..`, empty or `.` components, backslashes, wildcards, commas, `:` and anything inside `.git` are rejected; the error names the key, the entry and where it was set.
- **A directory covers everything under it.** A directory rule and a file rule for the same path conflict and are refused.
- **Unmatched global entries are ignored silently.** A global rule is checked against each repository the launch mounts. Where the path does not exist, or the repository is not part of the launch, the entry is skipped with no message, placeholder or runtime requirement, so one global list can name `node_modules`, `.venv` and `target` for every repository. Entries from repo and project files, the environment and `--set` are explicit and apply even when the path does not exist yet.
- **Sources add up.** For each repository, rules combine in this order: matching global entries, that repository's own file (in a project, every repository's own file), the project file, `AWMAN_WORKSPACE_EXCLUDED_DIRS` / `AWMAN_WORKSPACE_EXCLUDED_FILES`, then `--set`. Duplicates are dropped, first one wins.
- **A workflow's `repos` only selects repositories.** It chooses which mounts take part in a step; it does not add or remove rules.
- **Independent of other exclusions.** These keys do not affect `agents.hostSettings.overrides.<agent>.exclude`, `.gitignore` or the image build context.

For example, with these three files:

```json
// ~/.awman/config.json (global)
{ "workspace": { "excludedDirs": ["node_modules"] } }

// api repository file
{ "workspace": { "excludedDirs": ["dist"] } }

// web repository file
{ "workspace": { "excludedDirs": [".next"] } }

// project file
{ "workspace": { "excludedDirs": ["build"] } }
```

a project launch that mounts `api` and `web` excludes `node_modules` (only if `api` has one), `dist` and `build` in `api`, and `node_modules` (only if `web` has one), `.next` and `build` in `web`. No layer replaces another; each only adds.

A project-file entry applies to **every** repository the launch mounts, relative to each repository's root, and applies even where the path does not exist. Each runtime refuses to exclude a directory that does not exist, so put a rule for a path that only one repository has in that repository's own file, or in the global file, where a missing path is skipped.

```sh
# One launch only (comma-separated, added to saved rules)
awman chat --set workspace.excludedDirs=app/node_modules

# Save for this repository
awman config set workspace.excludedDirs app/node_modules,packages/ui/node_modules
```

**Inspect and remove.** `awman config show` and `awman config get workspace.excludedDirs` list the entries of each configuration file and the combined list, which also includes environment and `--set` additions. `awman config set` edits the list of the layer you choose. An empty list, a reset or `awman config unset` clears only that layer, so to stop excluding a path, remove it at each source that supplies it.

**Before downgrading.** An awman version that predates these keys does not know `workspace`. Remove the settings first (`awman config unset workspace.excludedDirs` and `workspace.excludedFiles` in each layer that sets them, including the project file, and unset the two environment variables), then downgrade.

### Show status in the terminal tab bar

To control status in your terminal's tab bar, use `tui.programStatus.emit`
(default `true`). It applies to terminals supporting OSC 7501 and can be set
globally or per repository. Disable it for one run with
`awman --set tui.programStatus.emit=false` or
`AWMAN_TUI_PROGRAM_STATUS_EMIT=false`.

`agents.programStatus.enabled` (default `true`) controls whether awman accepts
OSC 7501 status reports from agents. When disabled, reports are ignored and
filtered from attached terminal output. TUI emission is a separate setting:
`tui.programStatus.emit` controls whether the TUI reports its tab status to a
supporting host terminal.

### Daemon terminal size and interaction

The global `daemon.terminal.cols` and `daemon.terminal.rows` settings (defaults
120 and 40) set the starting size for daemon-managed interactive terminals.
Changing them affects new terminals; a running terminal keeps its current
size. Network terminal viewers may send input only when
`daemon.terminal.remoteInput=true` and the command also permits remote input.

Squad runs are always interactive: each runs in a terminal-sized PTY you can
watch from its task tab, and there is no setting for it. The former
`daemon.features.squad.interaction` and `daemon.features.squad.allowOverride`
keys are retired. A value left in your global config, `--set` option or
`AWMAN_DAEMON_FEATURES_SQUAD_*` environment variable is ignored with a warning
naming the key, and awman drops it from the file the next time it saves the global
config; `awman config set` for either key is refused.

Other daemon features choose whether unattended agents use a PTY (`interactive`) or
piped print mode (`headless`). The default for pushed worker jobs is
`daemon.features.worker.push.interaction`=`headless`. Its `allowOverride` setting,
default `true`, controls whether an individual run may request the other mode.
These settings are global and
live. A request for a disallowed override is rejected before it is queued.
`daemon.features.worker.pull.interaction` (`interactive` by default) controls
pulled work; `workServers.<name>.interaction` can override it for one linked
server. These settings are live. See [Workers and Work Servers](17-workers-and-work-servers.md)
for supported work item fields and pull behavior.

### Work server links

`awman link <https-url>` creates a global `workServers.<name>` entry and
stores the server token in owner-only state outside the config file. See
[Link a work server](17-workers-and-work-servers.md#link-a-work-server) for
device approval and token options. Manage a link through config:

```sh
awman config get workServers
awman config set workServers.team.labels.pool laptops
awman config unset workServers.team
```

Unsetting the whole `workServers.<name>` entry removes its stored token after
any active leases from that server finish.
Owner-configured label keys must be lowercase, may have one namespace, and
cannot start with `awman/`. Enabled linked servers register with the daemon's
pull worker. `claim` selects automatic claiming or manual picking, and
`maxConcurrentJobs` limits leases from that server. These settings and
`daemon.features.worker.pull.*` apply live. `tui.worker.enabled` controls the
TUI queue panel and its instance-owned manual worker.

### Adjust terminal scrollback

```sh
awman config set tui.scrollbackLines 20000 --global   # all projects
awman config set tui.scrollbackLines 5000             # this repo
```

A 10,000-line buffer at 80 columns uses roughly 3 MB per tab. Increase for long build logs; decrease when running many tabs.

### Pass API keys into agent containers

awman never forwards your whole environment into a container — name each variable explicitly as an `env()` overlay:

```sh
awman config set overlays "env(ANTHROPIC_API_KEY),env(OPENAI_API_KEY)" --global
```

Or per-invocation: `awman chat --overlay "env(ANTHROPIC_API_KEY)"`. See [Overlays](08-overlays.md) for the full syntax and [Agent Sessions](03-agent-sessions.md) for per-agent authentication details.

### Switch container runtime

```sh
awman config set runtime.kind docker     # default
awman config set runtime.kind apple      # macOS only (Apple Containers)
awman config set runtime.kind builtin    # experimental; Apple Silicon or Linux x86_64 with KVM
```

See [Runtimes](#runtimes) below. The `builtin` runtime also has its own `runtime.builtin.*` settings (VM size, image sources); see [Builtin runtime settings](#builtin-runtime-settings).

### Choose ACP launch mode

To use ACP by default in this repository:

```sh
awman config set agents.launchMode acp
```

For one run, `--set agents.launchMode=acp` (or `AWMAN_AGENTS_LAUNCH_MODE=acp`) does the same without touching a file. The allowed values are `stdio` (the default) and `acp`. To choose what happens when a workflow step's agent does not support ACP, set `agents.acpFallback`:

```sh
awman config set agents.acpFallback stdio
```

Its allowed values are `error` (the default) and `stdio`. See [ACP launch mode](03-agent-sessions.md#acp-launch-mode).

### Custom work item paths

By default awman looks for work items in `aspec/work-items/` and uses `aspec/work-items/0000-template.md` as the template for `awman new spec`. To use different paths:

```sh
awman config set workItems.dir docs/work-items
awman config set workItems.template docs/work-items/0000-template.md
```

Relative paths start at the repository root (the primary repository in a named project).
An absolute path inside that root is also valid. Named projects may explicitly use
their project folder; see [project path rules](#precedence-in-a-named-project).
Templates must be regular files inside an allowed root. Paths and symlinks that
escape it are refused, since `new spec` may publish the template text to a tracker.

For local creation, the work item directory must also stay inside the repository
so the authoring agent can edit it through the repository mount. A missing
configured template is an error; awman does not substitute a minimal spec.

### Cap concurrent agents in a workflow

```sh
awman config set workflows.maxConcurrentSteps 2 --global   # machine-wide default
awman config set workflows.maxConcurrentSteps 4            # this repo only
```

Or per-invocation, without touching any config file:

```sh
awman exec workflow aspec/workflows/implement-hard.toml --set workflows.maxConcurrentSteps=2
AWMAN_WORKFLOWS_MAX_CONCURRENT_STEPS=2 awman exec workflow aspec/workflows/implement-hard.toml
```

Leaving it unset (the default) means unlimited — every step whose dependencies are satisfied launches immediately. Lower it to match your machine's CPU/memory budget or your Docker daemon's capacity. The same key is the cap the dynamic-workflow leader is told about. Interactive final groups launch all remaining agents together so they can stay alive through review. See [Parallel workflows](05-workflows.md#parallel-workflows).

### Configure dynamic workflow agents, models, and leader

```sh
awman config set workflows.dynamic.defaultLeader claude::claude-opus-4-8
awman config set workflows.dynamic.agentsToModels.claude "claude-opus-4-8, claude-sonnet-4-6"
awman config set workflows.dynamic.guidance "Never spawn more than two agents in parallel."
```

`workflows.dynamic.agentsToModels` is a map from agent name to a list of models; set one agent at a time, as above (`config unset workflows.dynamic.agentsToModels.claude` removes the mapping). `workflows.dynamic.guidance` is a list of instructions the leader agent must follow whenever it designs a workflow; layers add to each other. Use `--global` to write to global config, or the TUI config dialog's Global or Repo column.

See [Dynamic Workflows](06-dynamic-workflows.md#configuring-dynamic-workflows) for the full reference.

### Custom Dockerfile path

By default awman builds the project base image from `<git_root>/Dockerfile.dev`. To use a Dockerfile elsewhere:

```sh
awman config set runtime.dockerfile docker/Dockerfile.base
```

In a named project, the path is resolved and limited by the project's [setup source](#precedence-in-a-named-project).

If the configured file doesn't exist, commands report the exact configured path rather than silently falling back to the default. `awman init` also offers to point at an existing Dockerfile interactively when no `Dockerfile.dev` is found. Its choices are to create `Dockerfile.dev` from the built-in template, use an existing Dockerfile, or skip. Dismissing the question (Esc), or leaving the path empty after choosing an existing Dockerfile, skips the step and creates no file. A headless `awman init` still creates `Dockerfile.dev` from the template. If the existing Dockerfile you name does not exist, is not a usable file or is outside the repository, `awman init` refuses it with an error before saving anything for the Dockerfile: no config is saved and no Dockerfile is created. (An `aspec/` folder you asked `awman init --aspec` to download earlier in the same run stays in place.) Pick a path that exists, or choose the template. `awman init` asks the work items directory and template questions with the same wording in the terminal, the TUI and a remote client; leaving the directory empty skips work items, and leaving the template empty means none.

### Restrict tools in yolo mode

```sh
awman config set agents.yolo.disallowedTools "Bash,computer"   # this repo
awman config set agents.yolo.disallowedTools ""                # an empty list
```

An empty repo list actively overrides a non-empty global list. To stop overriding, `awman config unset agents.yolo.disallowedTools`. See [Permission modes](03-agent-sessions.md#permission-modes).

### Pass extra flags to an agent

To pass an agent a flag awman doesn't add on its own (for example, one a new agent release needs before awman knows about it), add it under `agents.flags`, keyed by agent name, in either config file:

```json
{
  "agents": {
    "flags": {
      "codex": ["--config", "model_reasoning_effort=high"],
      "claude": []
    }
  }
}
```

awman appends each agent's list to the command it launches, after the flags awman adds itself (mode, model, tools, system prompt) and before the initial prompt. With `--yolo`, the printed command for an interactive codex session looks like:

```text
codex --no-daemon --dangerously-bypass-approvals-and-sandbox --config model_reasoning_effort=high "<prompt>"
```

The list applies to every launch of that agent, interactive and headless (`codex exec`, `claude --print`). So pick flags both modes accept, or set them per run with `--agent-flag`. awman already runs interactive Codex with `--no-daemon`, so don't add it here: awman drops it from interactive launches rather than pass it twice, warns at launch, and `codex exec` rejects it.

- **One entry per argument.** A flag that takes a value is two entries (`["--config", "key=value"]`) or one entry in its `=` form (`["--config=key=value"]`). Entries are passed exactly as written; there is no shell parsing.
- **Repo replaces global, per agent.** In the example, the repo's `"claude": []` turns off a global `claude` entry for this repo. Because maps replace as a whole when a higher layer sets them, `agents.flags` entries come from one layer at a time per agent: set the entry in the layer you want it from.
- **For one run, use `--agent-flag`.** `awman chat --agent-flag=--search` replaces the configured list for the agent that command launches. See [`--agent-flag`](03-agent-sessions.md#--agent-flag-arg).
- **Workflows:** every step gets the entry for the agent that step runs, including steps a dynamic workflow's leader generates, and the leader itself. Runs in a worktree (`--worktree`, `--yolo`, `--auto`, `--dynamic`) read `agents.flags` and the repo's `agents.default` from the repository you launched from, so an edit you haven't committed still applies.
- **Remote runs:** `remote exec prompt` and `remote exec workflow` forward `--agent-flag` to the remote host. Without it, the remote host uses its own `agents.flags`.

`agents.flags` is edited in the config file; `config set agents.flags.<agent>` works for values that don't start with `-`.

### Control credential injection (`agents.auth.mode`)

By default awman injects host keychain credentials into agent containers (`keychain` mode). Two alternatives are available for harnesses that supply credentials through other means:

```sh
awman config set agents.auth.mode passthrough
```

| Value | Behaviour |
|---|---|
| `keychain` (default) | Inject host keychain credentials. When the repo also declares `env(ANTHROPIC_API_KEY)` (or another credential that covers the same provider) **and that variable is set on the host**, the keychain OAuth token for that provider is automatically suppressed at injection time — the container receives exactly one set of credentials per provider. If the declared passthrough var is not set on the host, the keychain credential is retained so the container is not left with zero credentials for that provider. |
| `passthrough` | No keychain credential injection; declared `env()` overlays still apply. Supply credentials via `env(VAR)` overlays. |
| `none` | No keychain credential injection; declared `env()` overlays still apply. |

`agents.auth.*` is repo scope (global or repo file), never task scope. Cloud harnesses that do not declare an anthropic env var remain on the default `keychain` path and continue to receive keychain OAuth unaffected.

### Automation timeouts

Three keys set the time budgets for [`--automation`](03-agent-sessions.md#automation---automation) launches. They use the normal duration syntax (`"90s"`, `"2m"`), the usual precedence (defaults, global config, repo config, task, environment, then `--set`) and can be reset with `awman config unset`. Each launch takes a snapshot of its values; a running execution keeps its own even if you change the config.

| Key | Default | Meaning |
|---|---|---|
| `agents.automation.startupTimeout` | `120s` | How long an automation launch may take to become ready for its task. Distinct from the first-output grace period used by ordinary launches |
| `agents.automation.cancelTimeout` | `20s` | Total time allowed to stop an owned agent after a cancellation is accepted: a graceful interrupt first, then a forced stop of only that agent's own resources. The default leaves room for Docker's 10-second stop grace period |
| `agents.automation.outputDrainTimeout` | `5s` | How long to collect remaining output after the agent exits; it may not exceed the cancel timeout |

Values must be between `1s` and `1h`. There are no timeout command-line flags; use `--set`, for example `awman exec prompt --settings-profile ci --automation --set agents.automation.startupTimeout=300s "…"`, or the derived variables such as `AWMAN_AGENTS_AUTOMATION_STARTUP_TIMEOUT=300s`. The keys can be set without enabling automation. Profile-backed launches without `--automation` use the same cancel and drain budgets when closing a profile, and do not gain automation's startup and admission requirements. Normal turns have no fixed duration limit.

`agents.stuckTimeout` is separate and advisory: it reports an agent that has gone quiet after its first output byte and never kills the agent or changes startup, readiness or completion. Each launch snapshots its effective value, including environment and `--set` overrides.

### Agent settings profiles

Named profiles (see [Settings profiles](03-agent-sessions.md#settings-profiles)) live below the repository's data directory:
`<data-home>/data/repos/<repo-key>/agent-profiles/<agent>/<name>/`.
`AWMAN_HOME` selects the data home; otherwise awman uses
`$XDG_DATA_HOME/awman`, falling back to `~/.awman`. A linked checkout invoked
directly has its own profiles. OpenCode 1.x and 2.x also have separate profiles.
Profile directories are private to you (mode 0700/0600), are refused if they would
fall inside the mounted workspace, and symlinked ancestors inside the private store
are refused.

Profile names use lowercase letters, digits, underscores and hyphens, starting
with a letter or digit, with at most 63 characters. Portable reserved device
names such as `con` and `nul` are refused. awman keeps the current and previous
consistent snapshot of each profile, with no time-based expiry; nothing deletes a
profile except you.

An Antigravity profile saved by an earlier awman used a different state layout and is refused at launch. Use a new profile name, which is seeded from your completed Antigravity setup; the old profile and its history are kept and need not be deleted. See [Antigravity and settings profiles](03-agent-sessions.md#antigravity-and-settings-profiles).

A profile has one writer at a time, enforced by an operating-system lock held for
the whole execution. States you may see in `awman agents profile list`:

| State | Meaning |
|---|---|
| `inactive` | No execution owns it; it can be launched with or deleted |
| `active` | An execution is running with it |
| `closing` | An execution ended or crashed and awman has not yet confirmed the container is gone and the snapshot is safe |

A `closing` profile cannot be launched with or deleted. Run
`awman agents profile close NAME --agent AGENT` to retry cleanup; if awman still
cannot sanitize the new snapshot, close keeps the previous consistent one. The next
launch with the profile, or a running daemon, also retries that cleanup and releases it
by itself once the container is gone, unless a cancelled run may still create its
container. A profile
used by a live command is never taken over by `close` — cancel that command instead.
`awman agents profile delete NAME --agent AGENT --yes` removes an inactive profile and
its history. Two commands never share one profile name: the second waits up to a
second for a command that only looks at the profile, and otherwise gets
`settings_profile_busy` (HTTP 409).


### Control credential refresh (`agents.auth.refresh.*`)

Under `keychain` auth mode, awman keeps Claude's containerized OAuth credential fresh for the life of a session: it periodically pings your host's Claude Code installation to rotate the token, then rewrites the staged credential file — see [Live credential refresh](04-security-and-isolation.md#live-credential-refresh). This is on by default. Tune it, or turn it off:

```json
{
  "agents": { "auth": { "refresh": { "enabled": true, "threshold": "20m", "tick": "60s" } } }
}
```

| Key | Type | Default | Meaning |
|---|---|---|---|
| `agents.auth.refresh.enabled` | bool | `true` | `false` is the kill switch: it restores the legacy behavior of injecting Claude's OAuth token once as an env var at container start, with no live refresh |
| `agents.auth.refresh.threshold` | duration | `20m` | Trigger a host-side refresh once the token has less than this left |
| `agents.auth.refresh.tick` | duration | `60s` | How often the refresh monitor checks token expiry while a credentialed session is live |

Precedence is per key: a repository value overrides the matching global value, which overrides the built-in default. **The squad daemon reads these from the global config only.** It builds its refresh monitor once, when the daemon starts, before any request has named a repository — so a repository-level value does not apply to work the squad daemon runs. Set them in the global file if you want them to govern squad.

**Who owns a credential.** Each agent's credential is refreshed by exactly one party: awman (Claude's Keychain-backed token, above), the provider's own CLI inside the container, or you (a fixed `env()` value that never changes during a run). awman never starts a second refresher and never writes a refreshed credential into a saved settings profile. Replacing a credential inside a running agent and restarting an agent to pick up a new one are not currently offered; the daemon does not advertise those capabilities (see [Credentials during long sessions](03-agent-sessions.md#credentials-during-long-sessions)). On Windows, awman's refresh keeps its previous per-process serialization, and awman logs that cross-process locking is unavailable there; on other platforms a lock shared by all awman processes on the same credential prevents two refreshes at once.

---

## Runtimes

`runtime.kind` selects how agent processes are isolated from your host machine:

| Value | Platform | Notes |
|---|---|---|
| `docker` (default) | Linux, macOS, Windows | Standard Docker; ephemeral containers torn down when the session ends |
| `apple` | macOS 26+ only | Native `container` CLI; same user experience as Docker. On Linux/Windows this value is an error, not a silent fallback. `docker()` is not supported under this runtime, and writable Git checkouts use nested mounts (see [Git protection by runtime](11-runtimes.md#git-protection-by-runtime)) |
| `builtin` | macOS on Apple Silicon and Linux x86_64 with KVM (experimental) | MicroVM per session embedded in the awman binary; supports writable Git checkouts with nested mounts; needs no Docker or `container` to run agents. Included in `awman-linux-amd64` and `awman-macos-arm64`; the macOS binary is ad-hoc signed (see [Gatekeeper and permissions](11-runtimes.md#the-macos-binary-gatekeeper-and-permissions)). Must be set explicitly in the global config. `awman ready` imports images from a configured source (and, with `runtime.builtin.builder.enabled`, can build them first in a local Docker or Apple Containers store). See [Runtimes](11-runtimes.md#builtin-microvm-experimental) |

`builtin` is experimental; its configuration value does not include that label. An unsupported host fails explicitly without falling back to another isolation model. An unrecognized value (e.g. a typo, or one of the old spellings) is also a fatal error. The removed Docker Sandboxes values `sbx` and `docker-sbx-experimental` are refused with a message that names the file, key and value; see [Migrating from Docker Sandboxes](11-runtimes.md#migrating-from-docker-sandboxes). CLI commands print the invalid value and the list of valid values, then exit; the TUI shows the same message in a startup modal (Enter quits). `runtime.kind` is global scope and fixed for each awman process (see [Settings fixed for an awman process](#settings-fixed-for-an-awman-process)): fix it in the global file and relaunch. Builtin is an experimental preview on macOS Apple Silicon and Linux x86_64 GNU/KVM; Linux ARM64 is not supported yet.


`awman ready` validates the configured runtime before any other check and reports which one is active. For full details on platform support, setup, and credential handling see [Runtimes](11-runtimes.md).

### Builtin runtime settings

The `runtime.builtin.*` keys are read only when `runtime.kind` is `builtin`. They can appear in both the global and the repo config; repo values win per key, and the `images` and `registries` maps are replaced as a whole when the repo sets them. Unknown keys are rejected. `network`, `vcpus`, `memory`, `rootDisk`, `mountQuota`, `registries`, the image sources and `builder.enabled` are resolved for each session from that session's own repo, so the TUI, the API and squad each honour the repo a session runs in, even when several repos share one awman process. A workflow worktree keeps the `runtime.builtin` settings of the checkout you launched from, so a narrowing you haven't committed still applies. An invalid repo setting (for example one that widens the global `network`) fails that repo's launches only; it doesn't stop a TUI or API server started in that repo, and other runtimes never read it.

`runtime.builtin.stateDir` is the exception: the state directory is process-wide, so it is global-only. A repository or project config file that sets it is refused with an error naming the key; set it in the global config, `AWMAN_RUNTIME_BUILTIN_STATE_DIR` or a startup `--set` instead.

```json
{
  "runtime": {
    "kind": "builtin",
    "builtin": {
      "vcpus": 4,
      "memory": "8GiB",
      "builder": { "enabled": true },
      "imageSource": { "type": "docker-local" },
      "images": {
        "awman-myproject-claude:latest": { "type": "archive", "path": "/opt/images/claude.tar" }
      },
      "registries": {
        "registry.example.com": {
          "caCert": "/etc/ssl/corp-ca.pem",
          "auth": { "type": "env", "usernameVar": "REG_USER", "passwordVar": "REG_PASS" }
        }
      },
      "network": { "mode": "public" }
    }
  },
  "network": { "hostPorts": [8765] }
}
```

`runtime.builtin.imageSource` is the default source for the selected agent image. For a non-default agent or a source that names only one image (such as an archive or fixed `reference`), use `runtime.builtin.images` with the awman image tag as the map key:

```json
{
  "runtime": {
    "builtin": {
      "images": {
        "awman-myproject-codex:latest": {
          "type": "archive",
          "path": "/opt/images/codex.tar"
        }
      }
    }
  }
}
```

An interactive CLI or TUI `awman ready` offers to set a missing source, previews the exact JSON and effective result, and shows which file will be written. When both scopes are available, you can choose repository or global config; the change is saved only after confirmation. Saving reloads configuration and continues that same `ready` run. Import sources provide existing images; enabling builds is separate and explicit through `runtime.builtin.builder.enabled` (default `false`). For a missing source, `--headless`/`-n`, `--json`, API session setup, and workflow prerequisites do not prompt or write source config; their errors identify `runtime.builtin.imageSource` or the tagged field ``runtime.builtin.images["<tag>"]``. Squad image preparation also does not prompt or write source config; its missing-image failure gives the tag and source setup guidance. See [Interactive image-source setup](11-runtimes.md#interactive-image-source-setup).

To build with Apple Containers instead of Docker, use an `apple-local` source:

```json
{
  "runtime": {
    "kind": "builtin",
    "builtin": { "builder": { "enabled": true }, "imageSource": { "type": "apple-local" } }
  }
}
```

| Key | Default | Meaning |
|---|---|---|
| `runtime.builtin.stateDir` | `<AWMAN_HOME>/builtin` | Private state root for imported images, catalog, control sockets and VM/session state; mode `0700`, no symlinks, keep it short. Process-wide (see above) |
| `runtime.builtin.vcpus` | `2` | Whole vCPUs per session VM (1–255) |
| `runtime.builtin.memory` | `4GiB` | Guest memory, 128MiB or more |
| `runtime.builtin.rootDisk` | `30GiB` | Writable root disk (everything outside the mounts), 256MiB or more; sparse, so it only uses host space as the agent writes |
| `runtime.builtin.mountQuota` | `30GiB` | How much the agent may add to each host mount, the workspace included, beyond what it already held (1MiB or more) |
| `runtime.builtin.imageSource` | unset | Default image source: an object whose `type` is `registry`, `docker-local`, `archive`, or `apple-local` (macOS) |
| `runtime.builtin.builder.enabled` | `false` | Opt in to local source-matched Docker or Apple Containers builds during `awman ready`, launches and workflow prerequisites (including worker leases and squad) when an agent image is missing; see [Building from a local image source](11-runtimes.md#building-from-a-local-image-source). Repository value overrides global |
| `runtime.builtin.images.<tag>` | `{}` | Per-image source; wins over `imageSource` for that tag |
| `runtime.builtin.registries.<host>` | `{}` | Per-registry `insecure`, `caCert`, and `auth` |
| `runtime.builtin.network.*` | `mode: public` | Guest network policy: `mode` (`public`/`allowlist`/`none`), `allow` (allowlist names), `nameservers` and `trustHostCas` (global config only) — see [Runtimes: Network](11-runtimes.md#network) |

Every source object, its fields, the registry settings, and the supported `apple-local` (Apple Containers) releases are described in [Runtimes: Image sources](11-runtimes.md#image-sources). There is no default image source: an interactive CLI or TUI `ready` run offers setup, while non-interactive and service flows report the missing fields without prompting or writing config.

The scalar keys can be set with `awman config set`; the object-valued ones (`imageSource`, `images.*`, `registries.*`) show as read-only in `awman config show` and are edited in the JSON file. A setting that fails validation (zero vCPUs or memory, a root disk under 256MiB, a zero mount quota, an empty source field, a `tls` block on a non-`tcp://` Docker host, an unsupported Docker host scheme) is an error that names the offending key.

`runtime.builtin.network` layers global and repo config so that a repo block may only narrow what the global block allows (a stricter `mode`, a subset of the global `allow` list) — never widen it, since repo config ships with the checkout and may be untrusted. This effective policy applies to every builtin launch in that repo, including TUI, API, and squad sessions. `nameservers` and `trustHostCas` are read from the global config only. A block that widens the ceiling, mixes `allow` or [`network.hostPorts`](#host-ports) with an incompatible `mode`, or names an IP/CIDR/`localhost` in `allow` is a validation error naming the offending key.

<a id="host-ports"></a>
### Services on your machine (`network.hostPorts`)

An agent reaches a service on your machine, such as an MCP server, at `host.awman.internal:<port>`. List the TCP ports that agents may use:

```json
{ "network": { "hostPorts": [8765] } }
```

A repository file may only narrow the global list, and an empty list switches the access off. `AWMAN_NETWORK_HOST_PORTS=8765,9000` sets it from the environment.

**Only the builtin runtime enforces the list.** On Docker and Apple Containers awman applies no egress policy: an agent can reach every port of your machine that its container network can reach, listed or not. On Docker the list only decides whether containers get the name. Apple Containers has no option that gives a container such a name. See [Runtimes](11-runtimes.md#services-on-the-host) for the address at which a service must listen.

`runtime.builtin.network.hostPorts` is the older name of this key. It still works, and awman warns when it finds it. If one file sets both, `network.hostPorts` counts and the other is ignored.

**Older versions.** An awman that predates `network` refuses every file that has it. In a repository file that you share, keep the older name until everyone has updated. Before downgrading, unset `network.hostPorts` in each layer that sets it.

---

## Reference: all keys

This table is generated from the same key table awman validates against, so it is always current. **Scope** says which files may hold the key (`global`: the global file only; `repo`: global or repo file; `task`: global, repo or a squad task file). **Live** says whether a running daemon applies a change without a restart. **Env** is the derived environment variable (`<NAME>` stands for a map entry's name, upper-cased, `-` as `_`); `—` means the key is not settable from the environment because it holds an object. Durations are written `500ms`, `30s`, `15m`, `2h`; sizes `512MiB`, `4GiB`.

Network listener keys use the form `daemon.network.listeners.<name>.<field>`.
The built-in `default` listener is `127.0.0.1:9876`, uses TLS, and serves the
worker feature; it is disabled until enabled. Custom named listeners start
disabled, with no features, and need an explicit `listen` address. The feature
choices are `worker`, `squad`, and `engine`. `tlsSans` is a list of DNS names
or IP literals used in a TLS certificate. The per-field defaults in the table
apply to custom listeners. Existing global configuration for the removed
`loopback` listener, any listener whose `transport` is `loopback_http`, or an
`allowedOrigins` field is ignored with one warning when the config is loaded;
the obsolete entries are dropped the next time awman writes the global config.

<!-- key-table:start -->
| Key | Type | Default | Scope | Sensitive | Live | Env | Meaning |
|---|---|---|---|---|---|---|---|
| `skills.setupDir` | string | `null` | repo | no | no | — | Primary repository setup skill folder, relative to the repository root. |
| `agents.default` | string | `null` | task | no | no | `AWMAN_AGENTS_DEFAULT` | Agent used when no --agent flag names one. |
| `agents.stuckTimeout` | duration | `"30s"` | task | no | no | `AWMAN_AGENTS_STUCK_TIMEOUT` | Inactivity after which an agent is reported as stuck. |
| `agents.launchMode` | enum `stdio\|acp` | `"stdio"` | task | no | no | `AWMAN_AGENTS_LAUNCH_MODE` | How an agent process is connected to awman. |
| `agents.acpFallback` | enum `stdio\|error` | `"error"` | repo | no | no | `AWMAN_AGENTS_ACP_FALLBACK` | What to do when ACP is requested for an agent that does not support it. |
| `agents.flags.*` | list<string> | `[]` | task | no | no | `AWMAN_AGENTS_FLAGS_<NAME>` | Extra arguments appended to the named agent's launch command. |
| `agents.yolo.disallowedTools` | list<string> | `[]` | task | no | no | `AWMAN_AGENTS_YOLO_DISALLOWED_TOOLS` | Tools an agent may not use in yolo mode. |
| `agents.auth.mode` | enum `keychain\|passthrough\|none` | `"keychain"` | repo | no | no | `AWMAN_AGENTS_AUTH_MODE` | How host credentials are injected into agent containers. |
| `agents.auth.refresh.enabled` | bool | `true` | global | no | no | `AWMAN_AGENTS_AUTH_REFRESH_ENABLED` | Refresh agent credentials while an agent runs. |
| `agents.auth.refresh.threshold` | duration | `"20m"` | global | no | no | `AWMAN_AGENTS_AUTH_REFRESH_THRESHOLD` | Refresh a credential when it expires sooner than this. |
| `agents.auth.refresh.tick` | duration | `"60s"` | global | no | no | `AWMAN_AGENTS_AUTH_REFRESH_TICK` | How often credential expiry is checked. |
| `agents.programStatus.enabled` | bool | `true` | repo | no | no | `AWMAN_AGENTS_PROGRAM_STATUS_ENABLED` | Collect program status from agents. |
| `agents.hostSettings.maxBytes` | size | `"128MiB"` | repo | no | no | `AWMAN_AGENTS_HOST_SETTINGS_MAX_BYTES` | Most bytes of one agent settings directory copied into a session (1KiB to 64GiB). |
| `agents.hostSettings.maxEntries` | int 1..1000000 | `5000` | repo | no | no | `AWMAN_AGENTS_HOST_SETTINGS_MAX_ENTRIES` | Most files and folders of one agent settings directory copied into a session. |
| `agents.hostSettings.overrides.*.maxBytes` | size | `null` | repo | no | no | `AWMAN_AGENTS_HOST_SETTINGS_OVERRIDES_<NAME>_MAX_BYTES` | Byte limit for the named agent's settings copy. |
| `agents.hostSettings.overrides.*.maxEntries` | int 1..1000000 | `null` | repo | no | no | `AWMAN_AGENTS_HOST_SETTINGS_OVERRIDES_<NAME>_MAX_ENTRIES` | Entry limit for the named agent's settings copy. |
| `agents.hostSettings.overrides.*.exclude` | list<string> | `[]` | repo | no | no | `AWMAN_AGENTS_HOST_SETTINGS_OVERRIDES_<NAME>_EXCLUDE` | HOME-relative files or folders of the named agent's settings that are not copied. |
| `agents.automation.startupTimeout` | duration | `"120s"` | task | no | no | `AWMAN_AGENTS_AUTOMATION_STARTUP_TIMEOUT` | How long an automation launch may take to become ready for a task (1s to 1h). |
| `agents.automation.cancelTimeout` | duration | `"20s"` | task | no | no | `AWMAN_AGENTS_AUTOMATION_CANCEL_TIMEOUT` | Total time to stop an owned agent after cancellation is accepted (1s to 1h). |
| `agents.automation.outputDrainTimeout` | duration | `"5s"` | task | no | no | `AWMAN_AGENTS_AUTOMATION_OUTPUT_DRAIN_TIMEOUT` | How long to collect remaining output after an agent exits; at most the cancel timeout. |
| `runtime.kind` | enum `docker\|apple\|builtin` | `"docker"` | global | no | no | `AWMAN_RUNTIME_KIND` | Agent runtime; `builtin` is experimental. |
| `runtime.baseImage` | string | `null` | repo | no | no | `AWMAN_RUNTIME_BASE_IMAGE` | Base image tag for setup and teardown containers. |
| `runtime.dockerfile` | string | `"Dockerfile.dev"` | repo | no | no | `AWMAN_RUNTIME_DOCKERFILE` | Dockerfile, relative to the repo root, that agent images are built from. |
| `runtime.builtin.stateDir` | string | `null` | global | no | no | `AWMAN_RUNTIME_BUILTIN_STATE_DIR` | Absolute private state directory of the builtin runtime (default <AWMAN_HOME>/builtin). |
| `runtime.builtin.vcpus` | int 1..255 | `4` | repo | no | yes | `AWMAN_RUNTIME_BUILTIN_VCPUS` | Whole vCPUs per builtin agent VM. |
| `runtime.builtin.memory` | size | `"4GiB"` | repo | no | no | `AWMAN_RUNTIME_BUILTIN_MEMORY` | Guest memory per builtin agent VM (at least 128MiB). |
| `runtime.builtin.rootDisk` | size | `"30GiB"` | repo | no | no | `AWMAN_RUNTIME_BUILTIN_ROOT_DISK` | Writable root disk per builtin agent VM (at least 256MiB). |
| `runtime.builtin.mountQuota` | size | `"30GiB"` | repo | no | no | `AWMAN_RUNTIME_BUILTIN_MOUNT_QUOTA` | How much a builtin guest may add to each host mount (at least 1MiB). |
| `runtime.builtin.builder.enabled` | bool | `false` | repo | no | no | `AWMAN_RUNTIME_BUILTIN_BUILDER_ENABLED` | Let awman ready build missing builtin images locally. |
| `runtime.builtin.imageSource` | object | `null` | repo | no | no | — | Where awman ready acquires builtin images that are not cached. |
| `runtime.builtin.images.*` | object | `{}` | repo | no | no | — | Per-image source overrides keyed by awman image tag. |
| `runtime.builtin.registries.*` | object | `{}` | repo | no | no | — | Registry host settings keyed by host[:port]. |
| `runtime.builtin.network.mode` | enum `none\|allowlist\|public` | `null` | repo | no | no | `AWMAN_RUNTIME_BUILTIN_NETWORK_MODE` | Builtin guest network policy; a repo may only narrow the global one. |
| `runtime.builtin.network.allow` | list<string> | `null` | repo | no | no | `AWMAN_RUNTIME_BUILTIN_NETWORK_ALLOW` | Names a builtin guest may reach in allowlist mode. |
| `runtime.builtin.network.hostPorts` | list<int> | `null` | repo | no | no | `AWMAN_RUNTIME_BUILTIN_NETWORK_HOST_PORTS` | Deprecated: use network.hostPorts, which wins when one file sets both. |
| `runtime.builtin.network.nameservers` | list<string> | `null` | repo | no | no | `AWMAN_RUNTIME_BUILTIN_NETWORK_NAMESERVERS` | DNS servers a builtin guest uses. |
| `runtime.builtin.network.trustHostCas` | bool | `null` | repo | no | no | `AWMAN_RUNTIME_BUILTIN_NETWORK_TRUST_HOST_CAS` | Install the host's trusted CA certificates in builtin guests. |
| `network.hostPorts` | list<int> | `null` | repo | no | no | `AWMAN_NETWORK_HOST_PORTS` | Host ports an agent may use as host.awman.internal:<port>; a repo may only narrow the global list. Enforced on the builtin runtime only. |
| `overlays` (additive) | list<string> | `[]` | task | no | no | `AWMAN_OVERLAYS` | Overlays applied to every agent container; layers add to each other. |
| `workItems.dir` | string | `"aspec/work-items"` | repo | no | yes | `AWMAN_WORK_ITEMS_DIR` | Work items directory, relative to the repo root. |
| `workItems.template` | string | `null` | repo | no | no | `AWMAN_WORK_ITEMS_TEMPLATE` | Work item template (default <dir>/0000-template.md). |
| `workItems.source` | string | `null` | repo | no | no | `AWMAN_WORK_ITEMS_SOURCE` | Default work item source: local, github, linear, or a trusted http provider. |
| `workItems.github.repository` | string | `null` | repo | no | no | `AWMAN_WORK_ITEMS_GITHUB_REPOSITORY` | GitHub owner/repo for work items (default: the repository's origin). |
| `workItems.linear.teamId` | string | `null` | repo | no | no | `AWMAN_WORK_ITEMS_LINEAR_TEAM_ID` | Linear team UUID used when new spec creates an issue. |
| `workItems.providers.*.baseUrl` | string | `null` | global | no | no | — | Base URL for a trusted HTTP work item provider. |
| `workItems.providers.*.tokenEnv` | string | `null` | global | no | no | — | Environment variable containing the HTTP provider token. |
| `workflows.maxConcurrentSteps` | int ≥ 1 | `null` | task | no | no | `AWMAN_WORKFLOWS_MAX_CONCURRENT_STEPS` | Cap on concurrently running workflow steps (null = unlimited). |
| `workflows.prerequisites.preflight` | enum `warn\|off` | `"warn"` | task | no | no | `AWMAN_WORKFLOWS_PREREQUISITES_PREFLIGHT` | Whether workflow prerequisites are checked before a run. |
| `workflows.prerequisites.unresolved` | enum `warn\|fail` | `null` | task | no | no | `AWMAN_WORKFLOWS_PREREQUISITES_UNRESOLVED` | What an unresolved prerequisite does (null = frontend default). |
| `workflows.prerequisites.gitIdentity.use` | enum `ask\|allow\|deny` | `"ask"` | task | no | no | `AWMAN_WORKFLOWS_PREREQUISITES_GIT_IDENTITY_USE` | Whether workflows may use a git identity. |
| `workflows.prerequisites.gitIdentity.name` | string | `null` | task | no | no | `AWMAN_WORKFLOWS_PREREQUISITES_GIT_IDENTITY_NAME` | Fixed git author name for workflows. |
| `workflows.prerequisites.gitIdentity.email` | string | `null` | task | no | no | `AWMAN_WORKFLOWS_PREREQUISITES_GIT_IDENTITY_EMAIL` | Fixed git author email for workflows. |
| `workflows.prerequisites.ssh.use` | enum `ask\|allow\|deny` | `"ask"` | task | no | no | `AWMAN_WORKFLOWS_PREREQUISITES_SSH_USE` | Whether workflows may use an SSH key. |
| `workflows.prerequisites.ssh.key` | string | `null` | task | no | no | `AWMAN_WORKFLOWS_PREREQUISITES_SSH_KEY` | SSH key under ~/.ssh offered to workflows. |
| `workflows.prerequisites.githubToken.use` | enum `ask\|allow\|deny` | `"ask"` | task | no | no | `AWMAN_WORKFLOWS_PREREQUISITES_GITHUB_TOKEN_USE` | Whether workflows may use a GitHub token. |
| `workflows.prerequisites.githubToken.envVars` | list<string> | `[]` | task | no | yes | `AWMAN_WORKFLOWS_PREREQUISITES_GITHUB_TOKEN_ENV_VARS` | Host variables a GitHub token is read from (empty = GH_TOKEN, GITHUB_TOKEN). |
| `workflows.prerequisites.githubToken.verify` | bool | `true` | task | no | no | `AWMAN_WORKFLOWS_PREREQUISITES_GITHUB_TOKEN_VERIFY` | Verify a GitHub token before a run. |
| `workflows.prerequisites.githubToken.acquire.argv` | list<string> | `null` | global | no | no | `AWMAN_WORKFLOWS_PREREQUISITES_GITHUB_TOKEN_ACQUIRE_ARGV` | Command that prints a GitHub token. |
| `workflows.prerequisites.githubToken.acquire.timeout` | duration | `"30s"` | global | no | no | `AWMAN_WORKFLOWS_PREREQUISITES_GITHUB_TOKEN_ACQUIRE_TIMEOUT` | How long the token command may run (at most 300s). |
| `workflows.prerequisites.githubToken.acquire.refresh` | enum `start\|before_teardown` | `"start"` | global | no | no | `AWMAN_WORKFLOWS_PREREQUISITES_GITHUB_TOKEN_ACQUIRE_REFRESH` | When the token command runs. |
| `workflows.prerequisites.allowApiClientGrants` | bool | `false` | global | no | no | `AWMAN_WORKFLOWS_PREREQUISITES_ALLOW_API_CLIENT_GRANTS` | Let API clients rely on stored prerequisite grants. |
| `workflows.dynamic.defaultLeader` | string | `null` | task | no | yes | `AWMAN_WORKFLOWS_DYNAMIC_DEFAULT_LEADER` | Default dynamic-workflow leader as agent::model. |
| `workflows.dynamic.agentsToModels.*` | list<string> | `[]` | task | no | yes | `AWMAN_WORKFLOWS_DYNAMIC_AGENTS_TO_MODELS_<NAME>` | Models a dynamic-workflow leader may schedule for the named agent. |
| `workflows.dynamic.guidance` (additive) | list<string> | `[]` | task | no | yes | `AWMAN_WORKFLOWS_DYNAMIC_GUIDANCE` | Instructions the dynamic-workflow leader follows; layers add (at most 50). |
| `workspace.excludedDirs` (additive) | list<string> | `[]` | repo | no | no | `AWMAN_WORKSPACE_EXCLUDED_DIRS` | Mount-root-relative directories hidden from the agent's live workspace view; layers add, none removes. |
| `workspace.excludedFiles` (additive) | list<string> | `[]` | repo | no | no | `AWMAN_WORKSPACE_EXCLUDED_FILES` | Mount-root-relative files hidden from the agent's live workspace view; layers add, none removes. |
| `worktree.naming.prefix` | string | `"awman"` | repo | no | no | `AWMAN_WORKTREE_NAMING_PREFIX` | Prefix of generated branch and worktree names; empty for none. Enter it without the separator (connor, not connor/). |
| `worktree.naming.prefixSeparator` | enum `/\|.\|-\|_` | `"/"` | repo | no | no | `AWMAN_WORKTREE_NAMING_PREFIX_SEPARATOR` | Separator between prefix and name: /, ., -, or _. |
| `worktree.naming.partSeparator` | enum `-\|_\|.` | `"-"` | repo | no | no | `AWMAN_WORKTREE_NAMING_PART_SEPARATOR` | Separator between name parts and before a numeric collision suffix: -, _, or .. |
| `worktree.onDirtyMergeTarget` | enum `ask\|commit\|stash\|fail` | `"ask"` | repo | no | no | `AWMAN_WORKTREE_ON_DIRTY_MERGE_TARGET` | What to do when the merge target has uncommitted changes. |
| `worktree.mergeFix.onFailure` | enum `ask\|agent\|keep` | `"ask"` | repo | no | no | `AWMAN_WORKTREE_MERGE_FIX_ON_FAILURE` | What to do when merging a worktree branch fails. |
| `worktree.mergeFix.promptTemplate` | string | `null` | repo | no | no | `AWMAN_WORKTREE_MERGE_FIX_PROMPT_TEMPLATE` | Prompt template, relative to the repo root, for the merge-fix agent. |
| `tui.scrollbackLines` | int ≥ 0 | `10000` | repo | no | no | `AWMAN_TUI_SCROLLBACK_LINES` | Scrollback lines kept per container terminal. |
| `tui.backend` | enum `auto\|daemon\|builtin` | `"auto"` | repo | no | no | `AWMAN_TUI_BACKEND` | Where the TUI runs commands: automatic selection, the daemon, or the builtin backend. |
| `tui.programStatus.emit` | bool | `true` | repo | no | no | `AWMAN_TUI_PROGRAM_STATUS_EMIT` | Emit program status from the TUI. |
| `tui.worker.enabled` | bool | `false` | repo | no | no | `AWMAN_TUI_WORKER_ENABLED` | Enable the TUI work queue panel (Ctrl+Q) and an instance-owned manual worker. |
| `tui.integrations.*` | object | `{}` | repo | no | no | — | Integration-specific TUI settings keyed by integration name. |
| `tui.integrations.*.enabled` | enum `auto\|on\|off` | `"auto"` | repo | no | no | `AWMAN_TUI_INTEGRATIONS_<NAME>_ENABLED` | Whether this TUI integration is selected automatically, enabled, or disabled. |
| `daemon.maxConcurrentJobs` | int ≥ 1 | `8` | global | no | yes | `AWMAN_DAEMON_MAX_CONCURRENT_JOBS` | Jobs the daemon runs at once. |
| `daemon.verboseSetup` | bool | `false` | global | no | yes | `AWMAN_DAEMON_VERBOSE_SETUP` | Log session setup in detail. |
| `daemon.terminal.cols` | int ≥ 1 | `120` | global | no | yes | `AWMAN_DAEMON_TERMINAL_COLS` | Default daemon terminal width. |
| `daemon.terminal.rows` | int ≥ 1 | `40` | global | no | yes | `AWMAN_DAEMON_TERMINAL_ROWS` | Default daemon terminal height. |
| `daemon.terminal.remoteInput` | bool | `false` | global | no | yes | `AWMAN_DAEMON_TERMINAL_REMOTE_INPUT` | Accept terminal input from network clients. |
| `daemon.network.listeners.*.enabled` | bool | `false` | global | no | yes | `AWMAN_DAEMON_NETWORK_LISTENERS_<NAME>_ENABLED` | Serve the API on the network listener. |
| `daemon.network.listeners.*.listen` | string | `null` | global | no | no | `AWMAN_DAEMON_NETWORK_LISTENERS_<NAME>_LISTEN` | host:port the API listener binds; changing it needs a daemon restart. |
| `daemon.network.listeners.*.tlsSans` | list<string> | `[]` | global | no | yes | `AWMAN_DAEMON_NETWORK_LISTENERS_<NAME>_TLS_SANS` | Extra names in the listener's TLS certificate. |
| `daemon.network.listeners.*.features` | list<string> | `[]` | global | no | yes | `AWMAN_DAEMON_NETWORK_LISTENERS_<NAME>_FEATURES` | Features served on the network listener. |
| `daemon.network.listeners.*.transport` | enum `tls` | `"tls"` | global | no | yes | `AWMAN_DAEMON_NETWORK_LISTENERS_<NAME>_TRANSPORT` | Listener transport. |
| `daemon.features.squad.enabled` | bool | `false` | global | no | yes | `AWMAN_DAEMON_FEATURES_SQUAD_ENABLED` | Run the squad scheduler. |
| `daemon.features.squad.maxConcurrentJobs` | int ≥ 1 | `1` | global | no | yes | `AWMAN_DAEMON_FEATURES_SQUAD_MAX_CONCURRENT_JOBS` | Squad runs at once. |
| `daemon.features.squad.maxConcurrentEvaluations` | int ≥ 1 | `2` | global | no | yes | `AWMAN_DAEMON_FEATURES_SQUAD_MAX_CONCURRENT_EVALUATIONS` | Squad evaluations at once. |
| `daemon.features.squad.envPersistence` | enum `keychain\|none` | `"keychain"` | global | no | yes | `AWMAN_DAEMON_FEATURES_SQUAD_ENV_PERSISTENCE` | Where the squad daemon persists pushed task environment. |
| `daemon.features.worker.enabled` | bool | `false` | global | no | yes | `AWMAN_DAEMON_FEATURES_WORKER_ENABLED` | Run the worker feature. |
| `daemon.features.worker.maxConcurrentJobs` | int ≥ 1 | `2` | global | no | yes | `AWMAN_DAEMON_FEATURES_WORKER_MAX_CONCURRENT_JOBS` | Worker jobs at once. |
| `daemon.features.worker.snapshotMethod` | enum `git-refs` | `"git-refs"` | global | no | yes | `AWMAN_DAEMON_FEATURES_WORKER_SNAPSHOT_METHOD` | How new workspace snapshots are stored. |
| `daemon.features.worker.push.enabled` | bool | `true` | global | no | yes | `AWMAN_DAEMON_FEATURES_WORKER_PUSH_ENABLED` | Accept jobs pushed by API clients. |
| `daemon.features.worker.push.interaction` | enum `interactive\|headless` | `"headless"` | global | no | yes | `AWMAN_DAEMON_FEATURES_WORKER_PUSH_INTERACTION` | Default interaction of pushed jobs. |
| `daemon.features.worker.push.allowOverride` | bool | `true` | global | no | yes | `AWMAN_DAEMON_FEATURES_WORKER_PUSH_ALLOW_OVERRIDE` | Let a pushed job choose its own interaction. |
| `daemon.features.worker.push.workDirs.allow` | list<string> | `[]` | global | no | yes | `AWMAN_DAEMON_FEATURES_WORKER_PUSH_WORK_DIRS_ALLOW` | Directories pushed jobs may run in. |
| `daemon.features.worker.push.workDirs.roots` | list<string> | `[]` | global | no | yes | `AWMAN_DAEMON_FEATURES_WORKER_PUSH_WORK_DIRS_ROOTS` | Directories whose children pushed jobs may run in. |
| `daemon.features.worker.pull.enabled` | bool | `true` | global | no | yes | `AWMAN_DAEMON_FEATURES_WORKER_PULL_ENABLED` | Register enabled work servers and claim eligible work items. |
| `daemon.features.worker.pull.interaction` | enum `interactive\|headless` | `"interactive"` | global | no | yes | `AWMAN_DAEMON_FEATURES_WORKER_PULL_INTERACTION` | Default interaction for pulled jobs. |
| `daemon.features.worker.pull.allowOverride` | bool | `true` | global | no | yes | `AWMAN_DAEMON_FEATURES_WORKER_PULL_ALLOW_OVERRIDE` | Allow work items and server entries to override pull interaction. |
| `daemon.features.worker.pull.workRoot` | string | `null` | global | no | yes | `AWMAN_DAEMON_FEATURES_WORKER_PULL_WORK_ROOT` | Root for pulled-job checkouts; null uses <data>/worker. |
| `daemon.features.engine.enabled` | bool | `false` | global | no | yes | `AWMAN_DAEMON_FEATURES_ENGINE_ENABLED` | Serve engine instances from the daemon. |
| `daemon.features.engine.allowEphemeral` | bool | `true` | global | no | yes | `AWMAN_DAEMON_FEATURES_ENGINE_ALLOW_EPHEMERAL` | Allow the daemon to start the engine feature on demand. |
| `daemon.features.engine.idleTimeout` | duration | `"15m"` | global | no | yes | `AWMAN_DAEMON_FEATURES_ENGINE_IDLE_TIMEOUT` | Idle time after which an unused on-demand engine stops. |
| `daemon.features.engine.maxConcurrentJobs` | int ≥ 1 | `8` | global | no | yes | `AWMAN_DAEMON_FEATURES_ENGINE_MAX_CONCURRENT_JOBS` | Engine jobs the daemon runs at once. |
| `workServers.*.url` | string | `null` | global | no | yes | `AWMAN_WORK_SERVERS_<NAME>_URL` | Base URL of a linked work server; required for every entry. |
| `workServers.*.enabled` | bool | `true` | global | no | yes | `AWMAN_WORK_SERVERS_<NAME>_ENABLED` | Whether this work server is enabled. |
| `workServers.*.claim` | enum `auto\|manual` | `"auto"` | global | no | yes | `AWMAN_WORK_SERVERS_<NAME>_CLAIM` | Claim automatically or wait for a person to pick work items. |
| `workServers.*.maxConcurrentJobs` | int ≥ 1 | `1` | global | no | yes | `AWMAN_WORK_SERVERS_<NAME>_MAX_CONCURRENT_JOBS` | Maximum concurrent jobs claimed from this server. |
| `workServers.*.interaction` | enum `interactive\|headless` | `null` | global | no | yes | `AWMAN_WORK_SERVERS_<NAME>_INTERACTION` | Optional interaction override for this server's jobs. |
| `workServers.*.labels` | map<string,string> | `{}` | global | no | yes | `AWMAN_WORK_SERVERS_<NAME>_LABELS` | Owner-configured worker labels for this server. |
| `workServers.*.labels.*` | string | `null` | global | no | yes | — | One owner-configured worker label; awman/ is reserved. |
| `workServers.*.imageBudget.maxImages` | int ≥ 1 | `null` | global | no | yes | `AWMAN_WORK_SERVERS_<NAME>_IMAGE_BUDGET_MAX_IMAGES` | Most lease-built images the worker keeps (20 when imageBudget is unset); oldest unused go first. |
| `workServers.*.imageBudget.maxBytes` | size | `null` | global | no | yes | `AWMAN_WORK_SERVERS_<NAME>_IMAGE_BUDGET_MAX_BYTES` | Most total bytes of lease-built images the worker keeps; unlimited when unset. |
| `workServers.*.allowEnv` | list<string> | `[]` | global | no | yes | `AWMAN_WORK_SERVERS_<NAME>_ALLOW_ENV` | Worker environment variables a lease from this server may request with env(NAME). |
| `workServers.*.allowSkills` | list<string> | `[]` | global | no | yes | `AWMAN_WORK_SERVERS_<NAME>_ALLOW_SKILLS` | Installed skills outside the default library a lease from this server may request with skill(name). |
| `remote.default` | string | `null` | global | no | no | `AWMAN_REMOTE_DEFAULT` | Target used when --remote names none. |
| `remote.targets.*.url` | string | `null` | global | no | no | `AWMAN_REMOTE_TARGETS_<NAME>_URL` | Target API URL (https://host:port); required for every entry. |
| `remote.targets.*.apiKey` | string | `null` | global | yes | no | `AWMAN_REMOTE_TARGETS_<NAME>_API_KEY` | Bearer API key for the target. |
<!-- key-table:end -->

---

[← Dynamic Workflows](06-dynamic-workflows.md) · [Next: Overlays →](08-overlays.md)
