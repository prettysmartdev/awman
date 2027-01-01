# awman 0.16: running aw inside awman for defence in depth

When I give a coding agent a container, its tools, its model client and my API key all end up in there together. awman 0.16 adds [aw](https://github.com/prettysmartdev/aw), my agent harness that runs each of those parts in its own WebAssembly sandbox, as a built-in agent. Now I can have both kinds of sandbox around the same agent.

---

```sh
# install or upgrade
curl -s https://prettysmart.dev/install/awman.sh | sh
```

---

## Two kinds of sandbox

awman starts every session in a container or a microVM, with one boundary around the agent and every program it runs. How strong that is depends on the [runtime](../11-runtimes.md#choosing-a-runtime): Docker containers share the host kernel, while Apple Containers and the experimental builtin runtime use lightweight VMs. Everything inside shares the workspace, the keys and the network that the box was given.

aw divides up the inside. The model client, the tools and the gate that approves tool calls are separate WebAssembly components. Each starts with no files, network, environment variables or programs, and I grant what it needs in a config file, the manifest. If I grant a program or a shell, though, it runs natively, outside Wasm, with the agent's rights.

Here is aw 0.3.0 on its own, with a dummy key and a scripted model that tells a tool to read the key, call a website and start a shell. Only the model client was given the key, the tool has no grants, and approval prompts are off. The model client sent the key with its requests. The tool got nowhere (output trimmed):

```
env name = "ANTHROPIC_API_KEY": failed
  environment variable not found
http_get url = "https://example.com/": failed
  http request denied
run program = "sh", args = ["-c", "env"]: failed
  Error::NotAllowed("`sh` is not on this hook's process allowlist")
```

With those grants added to its manifest entry, the same tool reads the key and starts the shell, so it's the manifest that stops it. A container alone can't do that, because the tool and the key are in the same box.

Granting by component is worth doing whatever harness you use. Simon Willison's [lethal trifecta](https://simonwillison.net/2025/Jun/16/the-lethal-trifecta/) is an agent with access to private data, exposure to untrusted content and a way to send data out. An agent in a single container often has all of them. For each component, ask what it can read, who could steer it and where it can send things. A file tool needs the repository but no network. A web tool needs a few hosts but not the repository.

Splitting the grants doesn't break the trifecta by itself. Every aw component can read the conversation, so a web tool could still send out a file that the file tool had put there. Granting it fewer hosts leaves fewer places to send it, and with none it can't make the request.

A granted shell isn't held to any of this. In the same setup, a tool granted `sh` could delete a test file outside the project directory.

awman covers that part by limiting what is there to delete. Its container or microVM gets my repository and whatever else I choose to mount. My home directory, SSH keys and Docker daemon aren't in it by default, so an `rm` on the wrong path there can't reach them.

What's left is everything I do put in the box. The workspace is writable by default, so a bad command can wreck my checkout or change its Git history. A shell has the agent's full rights in there, so grant one only if you'd trust it with the keys too.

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

Squad tasks can't use aw in this release. My squad is a group of agents handling recurring tasks, and it now sits [beside my projects in the TUI](../12-squad.md#squad-in-the-tui), with a dashboard and a workflow tab for each running task. I can quit the TUI while they work, and the tabs come back with their terminal history when I reconnect.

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
