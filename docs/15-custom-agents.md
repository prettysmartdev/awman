# Custom Agents

awman ships with these built-in agents: `claude`, `codex`, `opencode` (OpenCode 1.x), `opencode-v2` (OpenCode 2.x), `cursor`, `copilot`, `cline`, `antigravity` and [`aw`](03-agent-sessions.md#aw-agent-wasm). A **custom agent** lets you add any other command-line coding agent without waiting for awman to support it. You describe the agent in a small TOML file — how to install it, how to launch it, which flags it understands — and awman treats it like any other agent: `awman chat --agent pi`, `awman config set agents.default pi`, a `agent = "pi"` workflow step, and so on.

Custom agents still run only inside containers. Nothing about a definition lets the agent run on your host (the one optional exception, the `[ping]` host check, is covered in [The optional host check](#the-optional-host-check-ping) and is always shown to you before you approve it).

---

## Where definitions live

| Scope | Location | Applies to |
|-------|----------|------------|
| Repo | `<repo>/.awman/agents/<name>.toml` | This repository only |
| Project-owned setup | `<project>/.awman/agents/<name>.toml` | Sessions using this project's project-owned setup |
| Global | `~/.awman/agents/<name>.toml` | Every repository |

The file name (without `.toml`) is the agent name. Names must match `^[a-z0-9][a-z0-9_-]{0,63}$` and cannot be one of the built-in agent names. A named project's selected setup source supplies its definitions: project-owned setup uses the project folder, while primary-repository setup uses the selected primary repository. A project session does not search sibling repositories. In Default sessions, if a name exists in both repo and global scope, the **repo definition wins**.

Referenced Dockerfiles (see [Escape-hatch Dockerfile](#escape-hatch-dockerfile)) live next to the TOML file. A global definition and its companion Dockerfile are available in project tabs too. For a project-owned setup, awman uses the companion source under the definition's normal trust rules to create or update that project's effective recipe at `/awman/project/.awman/Dockerfile.<name>`; the global definition directory is not mounted. A hand-maintained project recipe at that path is used as-is.

---

## Creating a definition

### `awman new agent`

```sh
awman new agent <name> [--global] [--from crush|maki|pi]
awman new agent pi --from pi
awman new agent pi --headless --prompt "Define the pi coding agent with its documented install and launch commands" --yolo
```

Awman collects a summary and launches an agent to author the definition. The
name identifies `.awman/agents/<name>.toml`; `--global` selects the personal
store. `--from` seeds the session with a shipped example, and `--from maki`
also provides its companion Dockerfile. `--from pi` starts from a definition
for the [pi coding agent](https://pi.dev) that already declares the skill
folders pi scans (`.pi/skills` and `.agents/skills`), passes common provider
API key variables through, and declares a `[ping]` host check to review before
approval. Existing targets are refused; use `edit agent` to change them.

A container-capable runtime and repository are required. `--prompt` supplies
the summary for headless use; `--json` implies headless mode. `--yolo` launches
the authoring agent in its configured most-permissive mode.

You can run `awman new agent` or `awman edit agent` from a project tab. Without
`--global`, the definition and companion Dockerfile are authored in that tab's
selected setup source: the project setup tree with project-owned setup, or the
primary repository setup tree with primary-repository setup. Global targets
keep their global scope. Project authoring requires a writable project
session; a read-only run is refused before a draft or starter file is
created. The resulting definition still needs review and approval with
`awman ready --agent <name>` before use.

The resulting definition is validated but is never built, run or approved by
creation. Review it with `awman ready --agent <name>` before using it. Global
files are authored through a private staged copy, without mounting your home.

### Letting an agent write it for you

awman ships a builtin skill, `create-custom-agent`, that walks an agent through researching a CLI and writing a valid definition. Pull the builtin skill library once, then mount the skill into a session:

```sh
awman new skill --pull builtin
awman chat --overlay "skill(awman/create-custom-agent)"
```

Then ask the agent, for example: *"Add support for the pi coding agent to awman."* In a Default tab, the agent writes `.awman/agents/<name>.toml` (and a Dockerfile if one is needed) inside the container; from a named project tab it writes into that project's selected setup source. It cannot run `awman` or touch your `~/.awman`. When it finishes, review the file, then run `awman ready --agent <name>` in the matching setup context to approve it and build the image. See [Overlays](08-overlays.md#skillname) for how `skill(awman/...)` resolves.

---

### Editing an existing definition

```sh
awman edit agent custom --headless --prompt "Correct the model setting"
awman edit agent custom --amend
```

`awman edit agent <name>` changes an existing definition (and its companion Dockerfile) in `.awman/agents/`, or in `~/.awman/agents/` with `--global`. The built-in agents are read-only. A definition that no longer validates after the edit is left as written, with the problems listed. Editing a definition **does not approve or run it**: awman reminds you that the changed definition must be approved again, and nothing is built or executed until you review it with `awman ready --agent <name>`. See [Editing existing artifacts](03-agent-sessions.md#editing-existing-artifacts).

## Definition reference

A definition is a TOML file with `schema = 1`. Unknown keys are rejected, so a typo is an error rather than silently ignored.

### Top-level keys

| Key | Type | Required | Meaning |
|-----|------|:--------:|---------|
| `schema` | integer | yes | Must be `1`. A higher value fails with `schema N requires a newer awman (this build supports 1)` |
| `display_name` | string | yes | Name shown in `ready`, status and the TUI |
| `description` | string | no | Short description |
| `homepage` | string | no | Project URL shown in the approval review |
| `[run]` | table | yes | How the agent is launched |
| `[modes]` | table | no | Flags for `--yolo`, `--auto` and `--plan`, and how `--plan` is delivered |
| `[automation]` | table | no | Lets `--automation`, `--settings-profile` and native resume reuse a first-party adapter (`adapter`) |
| `[tools]` | table | no | Flags for allowed / disallowed tool lists |
| `[workspace]` | table | no | Named-project eligibility (`projects`, default `true`) and how extra directories are passed |
| `[system_prompt]` | table | no | How awman delivers system prompt text (default `delivery = "none"`) |
| `[acp]` | table | no | Presence enables ACP launch mode |
| `[ping]` | table | no | Optional host check run by `awman ready` |
| `[settings]` | table | no | Host settings directory and optional selection of its contents, plus skills directory |
| `[auth]` | table | no | Host environment variables to pass through |
| `[image]` | table | yes | How to build the agent image |

### `[run]`

| Key | Type | Meaning |
|-----|------|---------|
| `command` | string array | **Required.** The interactive entrypoint, as argv. `command[0]` is a bare binary name or an absolute container path. No shell is involved |
| `non_interactive` | string | Token appended for `-n` / `--headless` / `exec` / workflow steps (for example `"-p"` or `"run"`). Omit it if the agent has no non-interactive mode |
| `output_format` | string | Structured output protocol for non-interactive API runs: `text` (default), `claude_stream_json` or `codex_json` |
| `interactive_only_flags` | string array | Flags appended only to interactive launches |
| `seed_prompt` | string or table | How the initial prompt is passed: `"positional"` (default) or `{ flag = "--prompt" }` |
| `model` | string | `"space"` (default, `--model NAME`), `"equals"` (`--model=NAME`) or `"unsupported"` |
| `env` | table | Literal environment variables always set in the container |

### `[modes]` and `[tools]`

`[modes]` takes optional arrays of argv tokens: `yolo`, `auto` and `plan`. Without a `yolo` or `auto` entry, passing that flag yourself is refused before launch; a defaulted one (such as the API and worker `--yolo` default) is not applied, and awman warns.

Setup reviews (`ready --refresh`, the `init` audit, and `project setup --audit`)
use your declared `auto` flags so the agent can edit the Dockerfile. Without
them, the agent keeps its normal approval behavior; awman does not enable yolo.
In a named project these reviews mount every repository; nothing needs declaring for that (see [`[workspace]`](#workspace)). awman refuses a missing capability before launch rather than leaving repositories out of the review.

Settings are mounted as private writable directories, including when project
skills are delivered beneath them. Skills are read-only. In named projects,
when skills are delivered, `skills_dir` may be separate from `host_dir` or
nested inside it (for example, `.pi/agent/skills`). A `skills_dir` equal to or
above `host_dir` is refused because its read-only mount would hide writable
settings. Agents can save configuration by atomically replacing files; writes
never propagate to your host settings. A custom agent
with its own folder-trust mechanism should declare the required startup flags in
`run.command` or its approved settings rather than relying on a built-in agent's
trust format.

**`--plan` is a native starting mode only.** It never makes the workspace read-only; use `--read-only-workspace` for that. A custom agent opts in by declaring how its own CLI starts in a plan or read-only mode:

| Key | Meaning |
|-----|---------|
| `plan` | Argv tokens added to every launch with `--plan` |
| `plan_interactive` | Override for interactive launches. Omitted: inherit `plan`. `[]`: interactive `--plan` is unsupported |
| `plan_headless` | Override for `--headless` launches. Omitted: inherit `plan`. `[]`: headless `--plan` is unsupported |
| `plan_kind` | `plan`, `read_only` or `custom` (default). Reported as the launch's native start mode |
| `plan_acp_mode` | ACP session mode id to select before the first prompt. Requires an `[acp]` table, is 1–64 characters of `A-Za-z0-9_.:-` and is never inferred from argv |

With no declared delivery for a route, `--plan` is refused with `native_capability_unavailable` before any image, mount or container work; the agent is never started with write access in its place. A kind or route key with no delivery at all is a validation problem. `--read-only-workspace` works on a custom agent with no plan declaration. awman checks `--agent-flag` and `agents.flags` values against the agent's declared mode selector and refuses a conflicting selection (`agent_mode_conflict`); only whole tokens are compared. `templates/agent-definition.toml` documents these keys.

`[tools]` takes optional `allowed_flag` and `disallowed_flag`. If a launch carries a tool list for an agent that declares no matching flag, awman refuses to launch rather than silently dropping the restriction.

### `[automation]`

`[automation]` has one key, `adapter`, naming the first-party adapter whose native profile layout, resume selector and lifecycle observation your agent shares: `claude`, `codex`, `opencode`, `opencode-v2`, `cursor`, `copilot`, `cline`, `antigravity`, `aw` or `osc7501`. To run aw itself, use the built-in: manifest selection and review apply only to it. Selecting it gives your agent `--settings-profile`, `--agent-session` and `--automation` using that adapter's mechanics. It does **not** grant a first-party credential source: credentials still come from your `[auth]` and `env()` overlays. `osc7501` provides best-effort interactive status only — no native identity, exact resume or structured headless result — and has no native full-lifecycle status, so `--automation=require_full` cannot deliver a task on it. Without `[automation]`, the profile and automation flags are refused for the agent.

### `[workspace]`

```toml
[workspace]
projects = true                    # the default; omit it
additional_dirs = "flag"           # flag | unrestricted | unsupported (default)
additional_dirs_flag = "--add-dir" # required with "flag", rejected otherwise
```

A custom agent works in a [named project](03-agent-sessions.md#which-agents-work-in-a-project) without any declaration. `projects` defaults to `true`, also when the table is missing, and **`projects = false` is the only opt-out**: every named-project launch of that agent is then refused before anything is prepared (`agent_projects_disabled`, exit code 2), including single-repository projects, workflow steps and setup `on_failure` agents. Default sessions are unaffected. The value must be a TOML boolean.

`additional_dirs` never enables or disables projects. It only says how the agent's CLI learns about the other mounted directories:

| `additional_dirs` | What awman does |
|---|---|
| `flag` | Passes `additional_dirs_flag` once for each additional directory. Requires `additional_dirs_flag` (a long flag such as `--add-dir`) |
| `unrestricted` | Passes nothing; the agent can already open any mounted directory |
| `unsupported` (default, or omitted) | Passes nothing. This is the legacy spelling of "no directory argument": the repositories are still mounted and the agent reads them. awman never guesses a flag |

Over [ACP](03-agent-sessions.md#acp-launch-mode), a custom agent receives the project's directories as the session's working directory and additional directories, whatever `additional_dirs` says.

**Project description.** A named-project launch also tells the agent about the project (repositories, paths, access, current directory). With a [`[system_prompt]`](#system_prompt) delivery, that goes through the delivery. Without one (no table, or `delivery = "none"`), awman puts it at the start of the agent's first prompt instead: the interactive first prompt, the headless task, or the first ACP prompt, followed by a `---` line and your task unchanged. With no task, stdio uses the description as its initial prompt; ACP waits for your first submitted prompt and prepends it there. It is sent once and is not repeated when a native session is resumed. Two deliveries still need a declaration: `agents-md` requires `additional_dirs = "flag"`, and a flag-based delivery cannot be used over ACP.


### `[system_prompt]`

| `delivery` | Required keys | Behaviour |
|------------|---------------|-----------|
| `none` (default) | — | No system prompt is delivered |
| `append-file` | `flag` | Appends the prompt to the agent's own prompt, from a file passed with `flag` |
| `append-inline` | `flag`, `key` | Appends the prompt through `flag`, as the config value named by `key` |
| `replace` | `flag` | Replaces the agent's default prompt, using a file passed with `flag` |
| `agents-md` | — | Delivers the prompt through an `AGENTS.md` file |
| `env-file` | `env` | Writes the prompt to a file and sets the environment variable `env` to its path |
| `add-dir` | `flag` | Passes the prompt's directory to the agent with `flag` |

Each delivery accepts only its own keys. Agents whose definition uses `delivery = "none"` still get their [context overlays](08-overlays.md#context-overlays-in-depth) mounted, but are not told about them automatically.

### `[acp]`

```toml
[acp]
command = ["pi", "--acp"]
```

The table's presence enables [ACP launch mode](03-agent-sessions.md#acp-launch-mode); `command` is the argv used for ACP launches.

### `[ping]`

See [The optional host check](#the-optional-host-check-ping).

### `[settings]`

| Key | Meaning |
|-----|---------|
| `host_dir` | Directory relative to your host `$HOME` (for example `".config/pi"`), copied into a private read-write directory at the same relative path inside the container |
| `host_paths` | Optional list of files and folders within `host_dir` to copy. Omitted copies the whole directory; `[]` copies nothing |
| `skills_dir` | Directory relative to the container home where `skill()` overlays are mounted read-only, one directory per skill (`<skills_dir>/<skill>/SKILL.md`). If omitted, an explicit skill request that needs delivery is refused; a project's automatic setup skills are skipped with a warning |
| `repo_skill_discovery` | Folders, relative to a repository root, that the agent's CLI scans for skills, most preferred first. Optional |

```toml
[settings]
host_dir = ".pi/agent"
host_paths = ["settings.json"] # copy only this file from the host settings directory
skills_dir = ".pi/agent/skills"
repo_skill_discovery = [".pi/skills", ".agents/skills"]
```

`host_paths` is relative to `host_dir`; entries are literal paths, not globs.
Selected unsafe files or trees are refused before images are prepared. A parent
of a listed path must be a directory; awman never copies a file in its place.
For example, the Pi settings above copy only `~/.pi/agent/settings.json` into
the session. Use `skills_dir = ".awman/skills"` instead when you want a
separate skills destination. With skills to deliver in a named project, a
skills directory can also be nested below the writable settings directory, as
in this example. If no skills are delivered, awman makes no skill mount.

### Host settings copy limits and exclusions

A custom agent's `host_dir` is copied under the same limits as a built-in agent's settings: **128 MiB and 5,000 entries by default**, configured with `agents.hostSettings.maxBytes`, `maxEntries` and `overrides.<name>.maxBytes|maxEntries|exclude`, where `<name>` is the definition's name. Over a limit, the launch stops with the same message and offers the same recovery. See [When host settings are too large](03-agent-sessions.md#when-host-settings-are-too-large) and [Host settings limits](07-configuration.md#host-settings-limits).

Per-agent settings accept the full custom definition name, including names of 64 characters.

```sh
# One launch
awman exec prompt "review" --agent pi \
  --set agents.hostSettings.overrides.pi.exclude=.pi/agent/cache

# Saved
awman config set agents.hostSettings.overrides.pi.maxBytes 256MiB
```

Two controls shape the copy, and they are different:

| | `settings.host_paths` | `agents.hostSettings.overrides.<name>.exclude` |
|---|---|---|
| Who sets it | The definition author, as part of the [approved](#security-and-approval) definition | You, in your config or on one launch |
| Meaning | An allow-list: only these paths are copied | A deny-list: these paths are left out of what would be copied |
| Changing it | Needs review and approval again | No approval needed; it never widens what the definition selects |

An exclusion applies to what `host_paths` selects: it can remove paths but cannot add any. A selection that is itself over a limit is refused the same way. Excluded paths are left out of the copy only; nothing is deleted from your computer, and a definition that depends on an excluded file may not work as written.

`repo_skill_discovery` tells awman where the agent looks for skills in your repositories. awman uses it to [choose a project's setup skill folder](03-agent-sessions.md#which-repository-folder-is-used) and to find [skill name overlaps](03-agent-sessions.md#skill-collisions-and-warnings): a warning is given only when a skill awman delivers shares a name with one in these folders. It never hides a folder or refuses a launch. Without it, awman checks a list of well-known skill folders for overlaps only; for setup skills it falls back to `skills.setupDir` and `.agents/skills`. Changing the field invalidates any existing [approval](#security-and-approval); definitions that require approval must be reviewed again.

`host_dir` is checked against a deny-list of sensitive directories — see [Security](#security-and-approval).

### `[auth]`

```toml
[auth]
env = ["PI_API_KEY"]
```

Names of host environment variables to pass through to the container. Variables that are set on the host are passed (masked as `***` in displayed commands); unset ones are skipped. This replaces the `env(VAR)` overlays you would otherwise need for the same variables. Squad tasks treat them the same way: when a task's agent (or an agent in its pool) is a usable custom definition, the squad daemon asks your terminal for these names exactly as it does for a task's `env(VAR)` overlays, and drops a held value once no task needs it. An unapproved definition asks for nothing.

### `[image]`

Exactly one of **install steps** or an **escape-hatch Dockerfile**:

| Key | Meaning |
|-----|---------|
| `install` | Array of shell commands, one `RUN` step each, run as root during the image build. Each entry must be a single line |
| `apt` | Extra Debian packages to install first |
| `needs_node` | `true` adds Node 20 before your install steps (for `npm install -g …`) |
| `binary` | Binary used for the build's smoke test; defaults to `run.command[0]` |
| `dockerfile` | Path (relative to the TOML) to a hand-written Dockerfile. Cannot be combined with `install`, `apt` or `needs_node` |

### Validation table

awman reports every problem it finds in one pass. The file is capped at 64 KiB and every array at 64 entries.

| Field | Rule |
|-------|------|
| `schema` | Must be `1` |
| `display_name`, `description`, `homepage` | No control characters; at most 256, 4096 and 2048 bytes |
| argv tokens (`run.command`, mode and tool flags, `acp.command`) | Non-empty, no NUL or newline characters, at most 1024 bytes. `run.command[0]` is a bare name or an absolute path |
| `ping.command` | Non-empty argv, at most 16 tokens. `command[0]` is a bare binary name (looked up on your host `PATH`) or an absolute path; relative paths like `./pi` are rejected. A program that resolves inside the repository, working directory or a linked worktree is not run |
| `system_prompt` | Each delivery requires exactly the keys shown above |
| `workspace` | `projects` must be a boolean. `additional_dirs_flag` is required (a long `--flag`) with `additional_dirs = "flag"` and rejected otherwise |
| `run.env` keys | POSIX environment names; `HOME`, `PATH`, `USER`, `AWMAN_*` and `LD_*` are rejected |
| `auth.env` | POSIX environment names; `AWMAN_*` and `SSH_AUTH_SOCK` are rejected |
| `settings.host_dir` | Relative, no `..`, not empty or `.`, and not on or under the [deny-list](#security-and-approval) |
| `settings.host_paths` | Requires `settings.host_dir`; at most 64 entries, each at most 1024 bytes and a non-empty normalized relative path (no `.`, `..`, absolute or drive path, empty component or backslash). Entries cannot contain control or bidirectional-formatting characters, reach a deny-listed host path, duplicate or overlap another entry. Missing selected paths are skipped; an empty list is valid |
| `settings.skills_dir` | Relative, no `..`; when a named project delivers skills, it must be separate from `settings.host_dir` or nested inside it |
| `settings.repo_skill_discovery` | At most 64 entries, each a relative path of at most 1024 bytes with no `.`, `..`, empty parts, backslashes or control characters. Links are never followed |
| `image.install` entries | Non-empty, single line, at most 4096 bytes |
| `image.apt` | Each entry matches `^[a-z0-9][a-z0-9+.-]*$` |
| `image.dockerfile` | A relative path inside the TOML's own directory (no `..`, no symlink escaping it); exclusive with `install`, `apt` and `needs_node` |
| `[image]` | Needs either `install` or `dockerfile` |
| `[run].output_format` | One of `text`, `claude_stream_json` or `codex_json` (default `text`) |

---

## Images

### Install steps

With `install`, awman generates `.awman/Dockerfile.<name>` for you from a hardened template: it starts from your project's base image, installs your `apt` packages and optional Node 20, runs each `install` entry as root, creates the unprivileged `awman` user and workspace, and finishes with a smoke test that the agent binary is on `PATH`. A minimal example:

```toml
schema = 1
display_name = "Pi"

[run]
command = ["pi"]
non_interactive = "-p"
output_format = "text"

[modes]
yolo = ["--yolo"]

[image]
needs_node = true
install = ["npm install -g --prefix=/usr/local @example/pi-coding-agent"]
```

`output_format` tells awman how to parse non-interactive output. `claude_stream_json` (Claude Code stream-JSON) and `codex_json` (Codex JSONL) add the matching CLI flags and give API clients `step_activity` events and, for `exec prompt`, the agent's `final_message`. awman does not infer the format from the agent name, so the CLI must actually support what you declare. Interactive and ACP launches always use text.

### Escape-hatch Dockerfile

For multi-stage builds or unusual needs, point `image.dockerfile` at a Dockerfile next to the TOML:

```toml
[image]
dockerfile = "pi.Dockerfile"
```

Start the file with `FROM {{AWMAN_BASE_IMAGE}}` to layer on top of your project's image; awman substitutes the placeholder when it copies the file into `.awman/`. If the line is missing, awman warns: `no FROM {{AWMAN_BASE_IMAGE}}; the project image will not be layered underneath`. If the image switches to a non-root `USER`, also set `ENV HOME` for that user: on Docker and Apple Containers, awman refuses an image whose non-root user has no declared `HOME`, because it cannot otherwise know where the agent reads its settings and credentials.

### Building on the default base

There is no published image for a custom agent: awman always builds it, on top of your project's image. If your project needs no image of its own yet, use awman's [default base](11-runtimes.md#what-the-default-base-holds) as the project image. It has Git, compilers, Python, Node.js and common command-line tools. Put one line in `Dockerfile.dev`:

```dockerfile
FROM ghcr.io/prettysmartdev/awman-base@sha256:<digest>
```

See [Pinning by digest](11-runtimes.md#pinning-by-digest) for how to read the digest. Two things differ in the definition of your agent:

- **Leave out `needs_node`.** The base already has Node.js 24.
- **Keep `--prefix=/usr/local` in `npm install -g` steps.** On this base, a global npm install without it goes to `/home/awman/.local`, the agent's home folder.

During a session the agent has no root access. It can still [install tools into its home folder](11-runtimes.md#installing-more-without-root) with `npm`, `pip`, `uv` or `rustup`, but they are gone when the container ends. Put what every session needs in `Dockerfile.dev` instead; see [Moving to your own image](11-runtimes.md#moving-to-your-own-image).

### How images are rendered and rebuilt

The generated file is `.awman/Dockerfile.<name>` and starts with a two-line header recording the hash of the definition it was generated from:

```
# awman-generated from <scope>:<path to name.toml> — definition sha256: <hash>
# Edit the agent definition and re-run `awman ready`; do not edit this file.
```

- `awman ready --agent <name>` writes the file when it is missing or when the definition changed (different hash), then builds the image. Use `--build` / `--no-cache` as usual to force a rebuild.
- After an edited definition is approved, the next launch updates its generated recipe. Docker and Apple Containers rebuild a stale image during launch. A hand-maintained recipe remains yours and is used as-is. To prepare the updated image immediately for your runtime, run `awman ready --agent <name> --build`.

Agent image names preserve ordinary lowercase names such as `pi`. Names that
are not valid image-name components receive a readable stem and a 12-character
hash of the exact agent name (for example, `pi-` becomes `pi.c5ad6cc121a4`),
so names such as `pi`, `pi-` and `pi_` keep distinct images. Older awman
versions may have built one of those agents under a different or shared image
name. The next launch builds it under the new name;
to rebuild immediately, run `awman ready --agent <name> --build`. awman leaves
the old image in place; remove it with `docker image rm <old-reference>` (or
the equivalent command for your runtime).

### Taking ownership of a rendered Dockerfile

If you need to tweak the generated Dockerfile by hand, **remove the header line** (the `# awman-generated from …` line). awman then treats the file as yours: it is never overwritten, and `ready` builds it as-is, noting `using hand-maintained .awman/Dockerfile.<name>; delete it to regenerate from <name>.toml`. To go back to generated output, delete the file and run `awman ready --agent <name>` again.

If the header is still present but the body differs from what the definition would generate, awman warns that the existing Dockerfile will be used and suggests the same two options (remove the header line to take ownership, or delete the file to regenerate it). A Dockerfile you own is a build input like any other — review it yourself, because the approval of the definition does not cover edits you make afterwards.

---

## Runtimes

Custom agents run on **Docker**, **Apple Containers** and **builtin**. See [Runtimes](11-runtimes.md).

---

## Security and approval

A custom definition is configuration that awman acts on — it decides which commands run in your image build and which host directory is mounted — so awman asks you to approve it first.

### The approval prompt

The first time a definition is used, awman shows a review and asks you to approve it:

```
awman: Approve agent definition 'pi'?
  …review…
  [y] Approve this definition
  [n] Do not approve
choice [y/n]:
```

The review shows, in order: the host command (if any — see below), the agent's display name, where the definition was loaded from, the homepage, the install steps (or the hand-written Dockerfile's path and size), the settings directory that will be copied into a private read-write session directory (with the `host_paths` selection shown as `copies only: ...` or `copies nothing`, and a warning if it overlaps a built-in agent's settings directory), the names of the auth variables, the run environment, any note about an existing Dockerfile, and the definition's SHA-256.

In the TUI the same review appears in a scrollable dialog: long commands wrap, ↑/↓ and PgUp/PgDn scroll, and a status line says whether more of the review is below. `y` is accepted only once you have scrolled to the end of the review (on a terminal too small to show it, approve from a larger one or from the CLI); `n` and Esc decline at any time. Control and bidirectional-formatting characters are shown as visible escapes (`\u{1b}`) everywhere in the review and in error messages, and are rejected in definition strings.

- **`y`** records the approval and continues.
- **`n`**, Esc or end-of-input stops with `agent definition '<name>' was not approved` (exit 1).
- **No one to ask** — `--headless`/`-n`, `--json`, no terminal, the HTTP API, or a squad task — never prompts. The command fails with `agent definition '<name>' (<path>) has not been approved for this repo; run 'awman ready --agent <name>' interactively to review it` (exit 2, or HTTP 403 through the API). `--yes` does not approve anything.

An unknown agent name exits with status 4 and lists the known agents; a definition that fails validation exits with status 1 and lists every problem.

### The trust store

Approvals are stored per definition in `~/.awman/trusted-agents.json`, keyed by the repository and the **content hash** of the TOML plus any Dockerfile it references. Change either file and the hash changes, so awman asks again. For a definition with `[ping]` the approval also binds the resolved, canonical path of the host program, so the check is asked again if either the definition or the program it resolves to changes. Approvals recorded by an earlier awman that covered only the definition need to be renewed once.

- **Repo definitions** always need approval, because anyone who can commit to a repository can change them.
- **Global definitions** (`~/.awman/agents/`) are your own files and need no approval — unless they declare `[ping]`, in which case they are reviewed like a repo definition.
- Definitions authored by `awman new agent`, including sessions seeded with `--from`, follow the same review rules as other definitions.

Run `awman ready --agent <name>` to review a definition interactively. `ready` reports the result as `agent definition: loaded from <scope>:<path> — trusted ✓` or `— approval not needed`.

### Host-path deny-list

`settings.host_dir` cannot point at, inside, or above these directories under your home: `.ssh`, `.gnupg`, `.aws`, `.azure`, `.config/gcloud`, `.kube`, `.docker`, `.awman`, `.netrc`, `.git-credentials`, `.config/gh`, `.password-store`, `.local/share/keyrings` and `Library/Keychains`. Comparison ignores ASCII case, and a symlink that leads outside your home or onto one of these is refused. Protection follows the real location too: awman's own data directory (wherever it lives, e.g. under `~/.local/share` or `AWMAN_CONFIG_HOME`) and the real target of a symlinked protected directory (say `~/.awman -> ~/state`) cannot be mounted either, nor any directory above them.

### No shell, no host execution

Every command in a definition is an argv array — awman never passes it through a shell on your host. Install steps are written into the image build as exec-form instructions, so they cannot spill into other Dockerfile lines. Environment variables in `run.env` and `auth.env` are only applied inside the container.

### The optional host check (`[ping]`)

Built-in agents get a quick check during `awman ready`: awman runs the agent on your host once, with a fixed greeting, to confirm it is installed and logged in. A custom agent can opt in to the same check by declaring `[ping]`:

```toml
[ping]
command = ["pi", "-p"]
```

- **What runs:** `command` on your **host** — the one place a custom definition can execute outside a container — with one of awman's built-in greetings (for example `Hello`) added as the last argument, from an empty temporary directory outside the repo, with a time limit of 60 seconds. It receives no environment from the definition. It runs only during `awman ready`, never during chat or workflows.
- **You see it first:** the approval prompt begins with the exact command and where it resolves on your `PATH`, for example:

  ```
  ⚠ `awman ready` will run this command ON YOUR HOST (not in a container):
      pi -p '<greeting>'
      (pi resolves to /usr/local/bin/pi on your PATH)
  ```

- **Where `command[0]` can come from:** a bare name is looked up only through absolute entries of your `PATH`; the approved, canonical path is the one that runs. A program that resolves inside the repository, the working directory or a linked worktree of it (including through a symbolic link) is never run, and `ready` reports it as refused rather than authenticated. A missing program is reported as not installed. Neither blocks container work.
- **Private working directory:** the check runs from an empty private directory and receives no task or repository content.
- **Without `[ping]`,** `awman ready` skips the host check for that agent and says so; the review reads ``no host command: `awman ready` will skip the host check``.
- Global definitions with `[ping]` are reviewed and approved just like repo ones.

Leave `[ping]` out unless you want the check.

---

## Using a custom agent

Once a definition is approved and its image built, the agent works anywhere a built-in agent name is accepted:

```sh
awman ready --agent pi          # review, approve, build the image
awman chat --agent pi
awman config set agents.default pi       # make it this repo's default
awman config set agents.default pi --global
awman init --agent pi           # init a repo with it (definition must already exist)
```

In workflows, set `agent = "pi"` on a step. awman checks and asks for approval of every distinct agent before the workflow starts. `config set agents.default` accepts built-in names plus custom agents defined in the scope you are writing to (repo config also accepts global ones); otherwise it fails with the list of valid agents and `define one with: awman new agent <name>`.

**Workflows and non-interactive mode.** Non-interactive runs rely on `run.non_interactive`. An agent whose definition has none has no print mode to switch to, so in a workflow step it may not exit on its own; you may need to finish or quit the step yourself. Prefer agents with a non-interactive mode for unattended workflows.

Models: `--model` works if `run.model` is `space` or `equals`; with `unsupported`, awman does not pass a model flag.

---

## Example: Gemini CLI

`gemini` is not a built-in agent. Google ended Gemini CLI access for consumer Google-login and AI-plan accounts on June 18, 2026; enterprise subscriptions and paid API keys still work. See [Gemini is no longer built in](03-agent-sessions.md#gemini-is-no-longer-built-in) for the full picture and for the built-in `antigravity` alternative. If you have a paid API key or an enterprise subscription, you can run Gemini CLI as your own custom agent. Create the definition with `awman new agent gemini`, or write `.awman/agents/gemini.toml` yourself:

```toml
schema = 1
display_name = "Gemini CLI"
homepage = "https://github.com/google-gemini/gemini-cli"

[run]
command = ["gemini"]
non_interactive = "-p"

[modes]
yolo = ["--approval-mode=yolo"]
auto = ["--approval-mode=auto_edit"]
plan = ["--approval-mode=plan"]

[auth]
env = ["GEMINI_API_KEY"]

[image]
needs_node = true
install = ["npm install -g --prefix=/usr/local @google/gemini-cli"]
```

If your project image is awman's [default base](#building-on-the-default-base), leave out `needs_node`.

Defining this agent is the whole migration: no built-in `gemini` is restored behind it. Until a `gemini` definition (or a switch to `antigravity`) exists, a `gemini` selection in `agents.default`, a workflow's `agent` field or a step is refused before any step starts, and the error names both options. Add `plan_kind = "plan"` to `[modes]` if you want `--plan` reported as a plan-mode launch.

Then run `awman ready --agent gemini` to review, approve and build it. Existing `agents.default: "gemini"` settings work again once the definition exists; the definition is yours to maintain, including the CLI version you install.

---

## Renaming a custom agent called `aw`

`aw` is now a built-in name. A custom definition at `.awman/agents/aw.toml` or `~/.awman/agents/aw.toml` is ignored, and awman warns that `'aw' is a first-party agent; custom definitions cannot replace it`. awman does not edit or delete your file. Before you upgrade:

1. Rename the definition and any companion Dockerfile (for example to `my-aw.toml`), and rename `.awman/Dockerfile.aw` if you maintain one.
2. Update every reference: `agents.default`, `agents.flags.aw`, `agent = "aw"` in workflows, agent-model maps and `--agent aw` in scripts.
3. Review and build it again with `awman ready --agent my-aw`.

To use the built-in instead, remove your definition and follow [aw setup](03-agent-sessions.md#set-up-aw).

---

## Migrating from crush and maki

`crush` and `maki` used to be built-in agents. They are now shipped as custom-agent examples so they follow the same rules as any other custom agent. If your config or workflows name them, create the definition once:

```sh
awman new agent crush --from crush          # repo only
awman new agent maki --from maki --global   # or for every repo
awman ready --agent crush                   # review, approve, build
```

Both examples declare `[ping]`, so the approval prompt shows the host command (`crush run '<greeting>'`, `maki --print '<greeting>'`) — approve it, or delete the `[ping]` table to skip the host check. The examples do **not** forward any provider API keys automatically. Add the variables your provider needs as `env(VAR)` overlays, or list them under `[auth] env` in your copy of the definition. The Crush example mounts `~/.config/crush` and uses `run` for non-interactive mode; the Maki example uses a Dockerfile (`maki.Dockerfile`) next to the TOML.

Anything that referred to `crush` or `maki` by name (`agent` in config, `agent = "crush"` in workflow steps, `--agent crush`) keeps working once the definition exists. Without it you get `unknown agent 'crush'; … define one with: awman new agent crush`.

Custom agent settings directories are copied with bounded, no-follow reads. The
entire declared directory is treated as configuration, since awman cannot infer
a custom agent's runtime layout. Links, special files and oversized copies fail
the launch. Point `settings.host_dir` at configuration, not a live state or cache
tree. Session changes are discarded and never written back to the host.
