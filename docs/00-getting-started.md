# Getting started

awman runs coding agents in isolated containers or microVMs. This guide uses Docker, the default runtime. For other runtimes, see [Runtimes](11-runtimes.md).

## Before you start

You need a Git repository, a running Docker daemon, and an account with a [supported agent](03-agent-sessions.md). Run these commands from the repository root.

## Install

```sh
curl -s https://prettysmart.dev/install/awman.sh | sh
```

The installer puts `awman` in `/usr/local/bin`. On Apple Silicon macOS or Linux, you can instead use Homebrew:

```sh
brew install prettysmartdev/tap/awman
brew upgrade awman
```

You can also [download a release](https://github.com/prettysmartdev/awman/releases), run `mise use -g github:prettysmartdev/awman`, or build from source with `make install`. Intel Macs are unsupported; the Linux x86_64 release needs glibc 2.35 or newer. See [Runtimes](11-runtimes.md) for platform details.

## Set up the repository

```sh
awman init                 # Claude Code
awman init --agent codex   # choose Codex instead
```

Follow the prompts to select or create `Dockerfile.dev` and, if useful, let the agent adapt it to your project's toolchain. Work item setup is optional. Commit `Dockerfile.dev` and `.awman/` to share the environment with your team.

## Check readiness

```sh
awman ready
```

This checks the runtime, images, and agent authentication. If you need images before logging in, use `awman ready --prepare-only`; it reports authentication as **not checked**. See [Agent sessions](03-agent-sessions.md#preparing-images-without-authentication-ready---prepare-only).

For a writable Git checkout, use Docker, Apple Containers or the builtin microVM. See [Git protection by runtime](11-runtimes.md#git-protection-by-runtime).

## Start from a ready image

You don't have to build an image before you try an agent. Starting with v0.16.0, awman publishes default agent images for `linux/amd64` and `linux/arm64` that anyone can pull without a login:

| Image | Contains |
|---|---|
| `ghcr.io/prettysmartdev/awman-codex` | Codex on the default base |
| `ghcr.io/prettysmartdev/awman-opencode` | OpenCode 1.x on the default base |
| `ghcr.io/prettysmartdev/awman-opencode-v2` | OpenCode 2.x on the default base |
| `ghcr.io/prettysmartdev/awman-base` | The default base alone: Git, compilers, Python, Node.js and common tools |

The [other built-in agents](11-runtimes.md#agents-without-a-default-image) have no published image; awman builds those locally. A default image is a starting point you choose in your project's setup. awman does not pick one for you when a project has no image.

Each awman release has its own tag, `vX.Y.Z`, which never changes. The `nightly` tag moves to the newest build that passed its tests. There is no `latest` tag. **Pin the image by digest**, so that everyone on the project runs exactly the same one. Read the digest of a release image with either tool:

```sh
docker buildx imagetools inspect ghcr.io/prettysmartdev/awman-codex:v0.16.0   # the "Digest:" line
skopeo inspect docker://ghcr.io/prettysmartdev/awman-codex:v0.16.0 --format '{{.Digest}}'
```

Then follow the part for your runtime. The images hold no credentials: you sign in to your agent with your own account, as with an image you built.

### On the builtin runtime

The [builtin microVM](11-runtimes.md#builtin-microvm-experimental) pulls the image directly, without a build or Docker. In your repository's `.awman/config.json`, add an entry for the agent image. Its tag is `awman-<repository folder>-<agent>:latest`; with a repository in `myproject` and Codex:

```json
{
  "agents": { "default": "codex" },
  "runtime": { "builtin": { "images": {
      "awman-myproject-codex:latest": {
        "type": "registry",
        "registry": "ghcr.io",
        "reference": "prettysmartdev/awman-codex@sha256:<digest>"
      }
  } } }
}
```

```sh
awman config set runtime.kind builtin   # once; a global setting
awman ready
```

`awman ready` pulls and checks the image. If the repository has no `Dockerfile.dev`, `ready` offers to create one; accept it. The builtin runtime doesn't build it unless you [turn on its builder](11-runtimes.md#building-from-a-local-image-source). Without the config entry, an interactive `awman ready` asks for an image source: choose **registry**, and enter `ghcr.io` and the same reference.

### On Docker or Apple Containers

These runtimes always build two images for a project, one from `Dockerfile.dev` and one from `.awman/Dockerfile.<agent>`. To use the default images, make each file a single line, so that the builds only pull. For Codex:

`Dockerfile.dev`:

```dockerfile
FROM ghcr.io/prettysmartdev/awman-base@sha256:<digest of awman-base>
```

`.awman/Dockerfile.codex`:

```dockerfile
FROM ghcr.io/prettysmartdev/awman-codex@sha256:<digest of awman-codex>
```

Then prepare the images:

```sh
awman ready --agent codex --build
```

Use the images of the same release in both files. With a one-line agent file, tools that you add to `Dockerfile.dev` don't reach that agent, because its image no longer builds on yours. When you need more tools, [move to your own image](11-runtimes.md#moving-to-your-own-image).

## Start an agent

```sh
awman
```

In the TUI command box, type `chat` and press **Enter**. Talk to the agent in the terminal window. **Ctrl-M** cycles the window through maximized, minimized, and hidden without stopping the session. To start directly from your shell, run `awman chat`.

If your agent's [host settings are too large](03-agent-sessions.md#when-host-settings-are-too-large), press **s** at the prompt to see which folders take up space. Use **x** to exclude a cache you recognize or **l** to adjust the limits, then **o** to retry once. Excluding a folder leaves the original files on your computer.

To try a custom agent, start with the [Pi example](15-custom-agents.md#awman-new-agent) after setting up your first agent. Your configured agent writes the definition. Review the settings, credentials and host check before approving it.

```sh
awman new agent pi --from pi
awman ready --agent pi
awman chat --agent pi
```

If you see a [skill collision warning](03-agent-sessions.md#skill-collisions-and-warnings), the session can continue. Check the warning to see which copy awman delivers and whether the agent might find another copy in your repository.

## Give awman a task

Once your agent is ready, you can give it a work item and let it plan and run a workflow in a separate Git worktree:

```sh
awman new spec
awman exec workflow --dynamic --work-item 0042
```

`new spec` asks for a title and summary, then an agent writes the work item. Use the number it creates in the workflow command. You can also use a GitHub issue with `--work-item github:84`, a Linear issue with `--work-item linear:ENG-123`, or a Markdown file path. Linear access needs `LINEAR_API_KEY` in the environment of the awman process that resolves the reference. Before starting, awman checks the workflow's image, Git and credential prerequisites. See [GitHub and Linear work items](10-github-integration.md), [Dynamic workflows](06-dynamic-workflows.md) for options and [Workflows](05-workflows.md) for writing your own steps.

When the [branch and worktree review](05-workflows.md#branch-and-worktree-names) opens, check the proposed branch and folder. Press **Enter** to accept them or **n** to edit them. For names like `team/42-fix-login` on future runs, set the prefix with `awman config set worktree.naming.prefix team`.

## Work across several repositories

Everything above runs in the **Default** project, which needs no setup: the repository you start awman in is mounted at `/workspace`. When one task spans several repositories, create a named [project](01-concepts.md#projects):

1. Run `awman` and press **Ctrl-P**.
2. Follow the wizard: name the project, add each repository, pick the primary one, and choose where the project's setup comes from.
3. In the first tab, which opens automatically, run `ready --refresh` if you chose project-owned setup and want an agent to adapt its Dockerfile to all the repositories. Then type `chat`.

With project-owned setup, type `new skill --project` in the project tab to [create a skill](03-agent-sessions.md#project-skills) for future sessions. To add model choices, flags or guidance, select the project with **Ctrl-P**, press **Ctrl-E**, then use **Ctrl-N** on the relevant row in [Project settings](07-configuration.md#editing-project-settings-in-the-tui).

Every repository in the project is mounted in the agent's container, under `/workspace/repos/<slug>`. You can return to the same project from your shell with `awman chat --project <name>`. Named projects work on Docker, Apple Containers and builtin runtimes, and agent support varies. Check [which agents work in a project](03-agent-sessions.md#which-agents-work-in-a-project) before you start. See [Projects in the TUI](02-using-the-tui.md#projects) for the full walkthrough.

You can also run `exec workflow --dynamic --work-item <ref>` in a project tab. The workflow can coordinate changes across the project's repositories; explicit `repo:<slug>:<ref>` work-item references resolve duplicate numbers. See [Workflows in a project](05-workflows.md#workflows-in-a-project). **Ctrl-T** opens another tab directly in the selected named project.

## Use a work server

To take tasks offered by a work server, use `awman link <server-url>`, then `awman queue` or the TUI's **Ctrl+Q** queue panel. The worker uses the same command engine and agent isolation as your own sessions. See [Workers and work servers](17-workers-and-work-servers.md) for setup and automatic claiming.

## Where to go next

- [Concepts](01-concepts.md) explains the main pieces.
- [Using the TUI](02-using-the-tui.md) covers navigation and shortcuts.
- [Agent sessions](03-agent-sessions.md) covers agents, permissions, authentication, and one-off prompts.
- [Workflows](05-workflows.md) covers multi-step work; [dynamic workflows](06-dynamic-workflows.md) let an agent design the steps; [GitHub and Linear work items](10-github-integration.md) explains tracker references and edits.
- [Command reference](14-command-reference.md) lists every command and flag.

[Back to contents](contents.md) · [Next: Concepts →](01-concepts.md)
