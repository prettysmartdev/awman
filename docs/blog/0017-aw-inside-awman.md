# awman 0.16: running aw inside awman for defence in depth

When I give a coding agent a container, its tools, its model client and my API key all end up in there together. awman 0.16 adds [aw](https://github.com/prettysmartdev/aw), my agent harness that runs each of those parts in its own WebAssembly sandbox, as a built-in agent. Now I can have both kinds of sandbox around the same agent.

---

```sh
# install or upgrade
curl -s https://prettysmart.dev/install/awman.sh | sh
```

---

## Two kinds of sandbox

awman starts every session in a container or a microVM, with one boundary around the agent and every program it runs. How strong that is depends on the [runtime](../11-runtimes.md#choosing-a-runtime): Docker containers share the host kernel, while Apple Containers and the experimental builtin runtime use lightweight VMs. With any of them, everything inside shares the workspace, the keys and the network that the box was given.

aw divides up the inside. The model client, the tools and the gate that approves tool calls are separate WebAssembly components. Each starts with no files, network, environment variables or programs, and I grant what it needs in a config file, the manifest. If I grant a program or a shell, though, it runs natively, outside Wasm, with the agent's rights.

Here is how the design should handle two cases. They're examples, and I haven't run them as tests.

**Example: a tool tries to read a key it wasn't granted.** Say a file tool turns out to be malicious and looks for my Anthropic key. The manifest gives the key to the model client, and aw passes the value only there. The tool has no environment variables, programs or hosts in its grants, so it can't read the key from the environment or make a web request. A container alone wouldn't stop this, because the tool and the key are in the same box.

**Example: a granted shell command misbehaves.** Say I grant `sh` so the agent can run tests, and a test script starts deleting files outside the project. aw limits which directories a component can open, but not what a program it starts can open. The script is still inside awman's container or microVM, which by default has my repository but not my home directory, SSH keys or Docker daemon.

There are still gaps. The workspace is writable by default, so a bad command can wreck my checkout or change its Git history. A shell runs in the same box as aw, so I assume it could get at any key I deliver there. And every aw component can read the conversation.

## Setting it up

Install aw on the host (awman can't launch it on Windows) and run `aw init` to write a manifest. It doesn't add a shell. If the agent should run commands or tests, add one yourself:

```toml
[[hook]]
name = "shell"
kind = "tools"
source = "aw:tools-shell@0.3"
permissions = { process = ["sh"], env = ["PATH", "HOME"], fs = [{ host = "{cwd}", mode = "rw" }] }
```

Then build the image and start a chat. awman only passes the model key in if an overlay names it:

```sh
awman ready --agent aw
awman chat --agent aw --overlay "env(ANTHROPIC_API_KEY)"
```

A manifest decides which code runs with my keys. If it, or anything it loads, is somewhere the agent can write, such as the repository, awman shows it to me and asks for approval before launch. It asks again when an approved file changes. `--yolo` approves aw's tool calls, but it never approves a manifest. The [aw guide](../03-agent-sessions.md#aw-agent-wasm) covers the rest.

## Squad beside your projects

Squad tasks can't use aw in this release, so this part is about the other agents. My squad is a group of agents handling recurring tasks, and it now sits [beside my projects in the TUI](../12-squad.md#squad-in-the-tui), with a dashboard and a workflow tab for each running task. I can quit the TUI while they work, and the tabs come back with their terminal history when I reconnect.

## Docker Sandboxes support is removed

In the last post I said experimental Docker Sandboxes (`sbx`) support had returned. I've changed direction. awman has its own builtin microVM runtime, which made `sbx` redundant. awman now refuses an old `sbx` configuration until you pick another runtime:

```sh
awman config set runtime.kind builtin --global   # or docker, or apple
```

`builtin` needs an Apple Silicon Mac or Linux x86_64 with KVM. The [migration notes](../11-runtimes.md#migrating-from-docker-sandboxes) have the requirements for all three.

## Also in 0.16

There are [ready-made images](../00-getting-started.md#start-from-a-ready-image) for Claude Code, Codex, OpenCode and aw. awman doesn't pick one by itself; you name it in your project's setup.

After a restart, the daemon picks up queued work and continues workflows from their saved steps. Interrupted prompts are reported as lost by default.

---

Read the [release notes](../releases/v0.16.0.md#upgrade-notes) before upgrading, especially if you use `sbx` or have a custom agent named `aw`.

---

Source and issues at [github.com/prettysmartdev/awman](https://github.com/prettysmartdev/awman). More at [prettysmart.dev](https://prettysmart.dev). Feedback and contributions welcome.
