# awman 0.15: projects that span repositories, work that keeps running

I keep running into tasks that don't fit inside one repository: an API change needs a client update, or a shared library needs changes in two services. I want an agent to see the pieces together, and I want to come back later without reconstructing where everything was running.

---

```sh
# install or upgrade
curl -s https://prettysmart.dev/install/awman.sh | sh
```

---

## Give the task its own project

Previously, I had to think about each repository as a separate awman workspace. With projects in 0.15, I can group the repositories a task needs, choose a primary repository, and give the whole group a shared setup. My API and client keep their own Git histories, but an agent can work with both in one session.

Press **Ctrl-P** in the TUI to create a project. The wizard asks which directories belong to it and whether setup should come from the primary repository or a project-owned folder. That second option is useful when no single repository describes the combined development environment. I can ask an isolated agent to adapt its Dockerfile with `ready --refresh` in the project tab.

Each repository gets its own mount at `/workspace/repos/<slug>`. Adding two sibling repositories never grants their parent directory. I can share notes through project context, and workflows can choose a working repository for each step or limit the repositories that step can access. Isolated runs create worktrees for every writable Git repository, so a task spanning the API and client has somewhere separate to make both changes.

Projects work with Docker, Apple Containers and the builtin runtime on macOS and Linux. Claude, Codex and Copilot support multiple repositories; other agents have restrictions described in the [project guide](../03-agent-sessions.md#which-agents-work-in-a-project). Ordinary shell sessions still use Default, so trying projects doesn't change my existing commands.

## Give running work a home

The other half arrived in 0.14: one daemon hosts the engine, worker and squad features. I used to have separate background services to manage. Now I have one place to inspect their status and shared capacity:

```sh
awman daemon start --background
awman daemon status
awman daemon logs --follow
```

A TUI using the daemon's engine can disconnect while admitted work continues. A worker can accept jobs through the API or claim them from a linked work server. My squad is a group of agents handling recurring tasks, using that same daemon for its scheduled work.

The versioned API matters here. A client can follow resumable events, retry a request with an idempotency key, or cancel a run explicitly. That lets a CI integration or another interface reconnect to existing work instead of guessing whether it should start again. The CLI remains useful for a command I want to finish in my shell.

## Smaller things that make daily use easier

Across these releases, Linux x86_64 gained experimental builtin microVMs with KVM, and experimental Docker Sandboxes support returned for selected agents. Squad history now shows workflow progress, and reconnecting to a terminal replays recent output.

Linear issues can drive work too:

```sh
awman exec workflow --dynamic --work-item linear:ENG-123
```

Set `LINEAR_API_KEY` in awman's environment first. Agent-assisted creation and editing cover specs, workflows, skills and agent definitions. The latest launch changes make prerequisite review and cancellation consistent across those paths, and fix pulled skills appearing at the wrong directory depth.

---

Projects are where I'm spending more of my time now: keeping the task's repositories together, with the daemon there when work needs to outlive a connection. Read the [0.14 upgrade notes](../releases/v0.14.0.md#upgrade-notes) and [0.15 release notes](../releases/v0.15.0.md) before updating older scripts.

---

Source and issues at [github.com/prettysmartdev/awman](https://github.com/prettysmartdev/awman). More at [prettysmart.dev](https://prettysmart.dev). Feedback and contributions welcome.
