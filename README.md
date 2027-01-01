<p align="center">
  <img src="docs/assets/brand/awman-banner.svg" width="640" alt="awman: agent workflow manager">
</p>

<p align="center">
  <a href="https://github.com/prettysmartdev/awman/actions/workflows/ci.yml"><img src="https://github.com/prettysmartdev/awman/actions/workflows/ci.yml/badge.svg?branch=main" alt="CI"></a>
  <a href="https://github.com/prettysmartdev/awman/releases/latest"><img src="https://img.shields.io/github/v/release/prettysmartdev/awman?label=release" alt="Latest release"></a>
  <img src="https://img.shields.io/badge/status-beta-blue" alt="Status: beta">
</p>

# awman - agent workflow manager

**Workspace + orchestrator for advanced agent workflows that tackle your hardest tasks, run safely in isolation.**

`awman` is a developer tool installed as a single rust binary. It allows you to easily create and execute custom, repeatable multi-agent workflows that automate best practices like clear specs, task breakdown, independent review, enforced tests, and autoremediation.

Give `awman` any task:
- The leader agent designs a custom workflow.
- The workflow is validated and executed in isolated containers or microVMs.
- Shared context system carries progress and decisions between agent steps.
- Workflows can open a PR and wait for passing CI.
- Combine Claude Code, Codex, OpenCode, aw, or any preferred code agent with your own subscriptions.
- Runs on your laptop, server, cluster, or homelab.

![Parallel agent workflow in the awman TUI](docs/blog/images/dynamic-workflows.png)

## One engine, five ways to use it

Use `awman` in whichever way fits the task: the [CLI](docs/14-command-reference.md) for commands and scripts, the [TUI](docs/02-using-the-tui.md) for live interaction, the [API](docs/09-api-and-remote-mode.md) for integrations, [your squad](docs/12-squad.md) for recurring tasks, or a [worker](docs/17-workers-and-work-servers.md) for jobs offered by a work server. Each path uses the same command engine and isolated agent execution.

## Make quality repeatable

- **A bespoke workflow for each task:** Your work item sets the goal, and [dynamic mode](docs/06-dynamic-workflows.md) designs a multi-agent workflow for it. You can also [define it yourself](docs/05-workflows.md). `awman` validates every workflow before running each agent in isolated environments.
- **Mix and match agents for better results:** Put implementation, review, and verification in separate steps, with different agents or models you choose. The change gets challenged before it reaches your PR.
- **Keep decisions in the loop:** `awman` workflows pass plans, notes, and intermediate results through shared [workflow context](docs/08-overlays.md#workflow-context). Later agents can build on earlier findings instead of rediscovering them.
- **Fix issues automatically.** Persistent workflow state lets you retry, step back, or resume when things go sideways. Use [`on_failure` agents](docs/05-workflows.md#step-remediation-with-on_failure) to automatically diagnose and fix a failed test or CI check and retry it.

## Keep each task contained and reviewable

- **Choose what agents can access.** Agents run in microVMs or containers with your workspace mounted. Use a separate Git worktree to keep edits out of your checkout. [Overlays](docs/08-overlays.md) can grant extra directories, skills or environment variables. Granting [host Docker access](docs/04-security-and-isolation.md#docker-socket-access) lets agents change files outside the workspace.
- **Continuous checks so everything stays green:** Workflow steps can run tests, commit and push changes, open a PR, and wait for CI results. Failing checks can automatically trigger an `on_failure` agent.
- **Delegate routine work to your squad:** The built-in [squad](docs/12-squad.md) can watch for any real world condition like new issues or failing PRs, and launch dynamic workflows automatically.
- **Return to a running task:** Attach to a squad run from the CLI or TUI and catch up with recent terminal output. The squad's run history shows the workflow steps and their outcomes.
- **Watch your squad alongside your projects:** Select Squad in the TUI project strip to see its dashboard and running workflow tabs. Quitting the TUI leaves those tasks running.
- **Fan out and get more done:** The [`awman` API](docs/09-api-and-remote-mode.md) supports scripts, webhooks, and remote worker setups on any server or cloud.

## Take work from a queue

[Work servers](docs/17-workers-and-work-servers.md) can offer jobs to a linked awman worker. Pick one from the TUI queue or let the daemon claim eligible work. Either way, the task uses the same workflow engine, setup checks, and agent isolation as work you start yourself.

## Work across repositories with projects

A [project](docs/01-concepts.md#projects) groups the repositories a task needs, such as an API and its client. Press **Ctrl-P** in the TUI to create one, choose its repositories and setup, then run an agent or workflow in a project tab. Each repository is mounted separately; awman never grants their shared parent directory. Workflow steps can choose their working repository and limit which repositories they can access.

Named projects support Docker, Apple Containers and the builtin runtime on macOS and Linux. See [agent support](docs/03-agent-sessions.md#which-agents-work-in-a-project) before choosing an agent. From your shell, use `awman chat --project <name>` to open a named project or `awman chat` to use Default.

## Get started

You'll need a project in a git repo, an account for your chosen agent(s), and a supported runtime such as Docker, Apple Containers, or the builtin microVM runtime: [supported runtimes](docs/11-runtimes.md).

```sh
curl -s https://prettysmart.dev/install/awman.sh | sh
```

Or install with Homebrew on Apple Silicon macOS or Linux:

```sh
brew install prettysmartdev/tap/awman
```

To try an agent without building its tools locally, choose a [published default agent image](docs/00-getting-started.md#start-from-a-ready-image). Images have immutable release tags and a moving `nightly` tag; pin a digest to share the same environment with your team.

Then start in your repository:

```sh
cd your-repo
awman init --agent codex
awman # open the TUI
```

Some commands: `init` prepares the project; `ready` checks the runtime and agent authentication. `new spec` launches an agent to turn your task summary into a numbered work item. `chat` runs your agent interactively. Then, run your first workflow:

```sh
awman exec workflow --dynamic --work-item ./path/to/spec.md
```

Review the [branch and worktree names](docs/05-workflows.md#branch-and-worktree-names) before the run. Press **Enter** to accept them or **n** to edit them. `awman` then generates the workflow and runs it in a separate Git worktree.

## Other ways to work

| Goal | Command |
|---|---|
| [Define the steps yourself](docs/05-workflows.md) | `awman exec workflow path/to/workflow.toml --work-item github:84 --worktree` |
| [Run a one-off prompt](docs/03-agent-sessions.md) | `awman exec prompt "Review this change for bugs"` |
| [Work directly with an agent](docs/03-agent-sessions.md) | `awman chat` |
| [Create a custom agent from the Pi example](docs/15-custom-agents.md#awman-new-agent) | `awman new agent pi --from pi` |
| [Turn a GitHub issue into a work item](docs/10-github-integration.md) | `awman new spec --work-item github:84` |
| [Run a Linear issue](docs/10-github-integration.md#linear-work-items) | `awman exec workflow --dynamic --work-item linear:ENG-123` |
| [Manage named projects](docs/07-configuration.md#managing-projects) | `awman project list` / `awman project show <name>` |
| [Create a skill in a project with its own setup](docs/03-agent-sessions.md#project-skills) | Type `new skill --project` in the project tab |
| [Update a spec, workflow, skill, or agent](docs/03-agent-sessions.md#editing-existing-artifacts) | `awman edit spec 42 --amend` |
| [Set up recurring squad work](docs/12-squad.md) | `awman squad add --interview` |
| [Rejoin a running terminal](docs/03-agent-sessions.md) | `awman attach <term-id>` / `awman squad attach <task>` |
| [Watch and manage live sessions](docs/02-using-the-tui.md) | `awman` |
| [Serve work through the API](docs/09-api-and-remote-mode.md#running-the-api-server) | `awman config set daemon.features.worker.enabled true`<br>`awman config set daemon.features.worker.push.workDirs.allow "$PWD"`<br>`awman daemon start --background` |
| [Pull jobs from a work server](docs/17-workers-and-work-servers.md#link-a-work-server) | `awman link https://work.example.com --name team` |
| [Review and pick queued work](docs/17-workers-and-work-servers.md#queue-and-picking-work) | `awman queue` / `awman queue pick` |
| [Check the unified daemon](docs/16-daemon.md#start-stop-status-and-logs) | `awman daemon status` |
| [Preview cleanup across installed runtimes](docs/13-cleaning-up.md) | `awman clean --dry-run` |

## Documentation

[Getting started](docs/00-getting-started.md) · [Security and isolation](docs/04-security-and-isolation.md) · [Command reference](docs/14-command-reference.md) · [License](LICENSE)

## Contributing

See [AGENTS.md](AGENTS.md) for repository instructions, build and test commands,
and the developer skills in [.agents/skills/](.agents/skills/).
