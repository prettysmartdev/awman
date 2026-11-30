# Concepts

These are the pieces you will see as you use awman. Start with [Getting started](00-getting-started.md) if you have not run a session yet.

## Isolated agent sessions

awman launches each agent in a container or microVM with your repository mounted inside (or, in a named [project](#projects), the project's repositories). The agent does not get your whole machine. You can grant specific files, environment values, skills, or SSH access with [overlays](08-overlays.md). A normal `awman ready` also makes a limited host-side agent check for authentication; see [Security and isolation](04-security-and-isolation.md).

`awman init` sets a default agent and prepares the project image. `Dockerfile.dev` describes your project's tools; `.awman/Dockerfile.<agent>` adds the agent. [Runtimes](11-runtimes.md) explains how image preparation differs outside Docker.

## Projects

A **project** is a named set of repositories (or plain working directories) that you work on together. Every session belongs to exactly one project for its whole life.

**The Default project** is what you get if you never create one. It has no setup and nothing to configure: a session mounts the current repository at `/workspace` and reads the usual repository and global settings. Creating named projects does not change Default or move your open tabs. `awman chat`, `awman exec …` and other commands run from your shell use Default.

**A named project** adds:

| Part | What it is |
|---|---|
| Repositories | One or more local directories, each with a short **slug** such as `api` or `web`. Every session in the project gets all of them, at `/workspace/repos/<slug>` |
| Primary repository | The one a new tab starts in. You choose a default, and can pick another for a particular tab |
| Setup source | One choice that says where the project's settings, Dockerfiles and images come from: the **primary repository**, or a **project-owned** folder kept by awman |
| Project folder | `~/.awman/projects/<name>/`, holding the project's `config.json` and, with project-owned setup, its Dockerfiles |
| Project context | Optional notes shared across the project's repositories, through [`context(project)`](08-overlays.md#contextproject-and-repository-context-in-a-project) |

Each repository keeps its own Git history. A project does not merge repositories, and awman never mounts their common parent directory.

You create and use named projects in the [TUI](02-using-the-tui.md#projects) (**Ctrl-P**) or the [web app](20-webapp.md#projects) (**+**). Then:

- [Agent sessions in a project](03-agent-sessions.md#agent-sessions-in-a-project) — what is mounted, which agents work, and what is not yet supported.
- [Project configuration](07-configuration.md#projects) — precedence, the setup source, and editing setup with an agent.
- [Workflows in a project](05-workflows.md#workflows-in-a-project) — choosing a repository per step.
- [Runtime support](11-runtimes.md#projects-and-runtimes) — named projects need Docker, Apple Containers or the builtin runtime, on macOS or Linux.

## Ways to work

| If you want to… | Use | Read |
|---|---|---|
| Talk to an agent | `awman` then `chat`, or `awman chat` | [TUI](02-using-the-tui.md), [agent sessions](03-agent-sessions.md) |
| Run one task and exit | `awman exec prompt "…"` | [Agent sessions](03-agent-sessions.md) |
| Run several planned steps | `awman exec workflow <file>` | [Workflows](05-workflows.md) |
| Let an agent design the steps | `awman exec workflow --dynamic --work-item <ref>` | [Dynamic workflows](06-dynamic-workflows.md) |
| Run tasks from a script or another machine | The daemon API or `awman remote` | [API and remote mode](09-api-and-remote-mode.md) |
| Delegate recurring work | `awman squad` | [Squad](12-squad.md) |

The [command reference](14-command-reference.md) lists the exact syntax and flags.

## Work items and workflows

A **work item** is a task description, usually a numbered Markdown file in `aspec/work-items/`. Project specs in `aspec/` are optional; they give agents context about your codebase. Use `awman new spec` to draft a work item.

A **workflow** is a TOML or YAML file that orders agent prompts and optional setup and teardown steps. Use `awman new workflow` to draft one, or `--dynamic` to have a leader agent design steps for a work item. Workflows can use a Git worktree so their changes stay separate until you review them. See [Workflows](05-workflows.md) and [Worktree isolation](04-security-and-isolation.md#worktree-isolation).

## Configuration

Repository settings live in `.awman/config.json`; personal settings live in `~/.awman/config.json`. A named project adds its own `config.json`, between the two in priority (and in place of the repository file when the project owns its setup). Command flags and environment overrides take priority over all of them. See [Configuration](07-configuration.md) for examples and the full key reference.

[← Getting started](00-getting-started.md) · [Back to contents](contents.md) · [Next: Using the TUI →](02-using-the-tui.md)
