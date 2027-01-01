# awman 0.16: running aw inside awman for defence in depth

Running a code agent inside a container or sandbox means that its tools, network clients and auth tokens are all nicely contained in there together, which protects a lot of things on your host machine. Even with the added protection, it still means that any [intentional](https://www.forbes.com/sites/maryroeloffs/2026/12/29/anthropic-shuts-down-claude-tracking-tool-after-users-cancel-subscriptions/) or [unintentional](https://cursor.com/blog/claude-code-extension-security-notice) unwanted code gets access to the contents of that sandbox, including potentially sensitive code, data, or credentials you are working with. awman 0.16 adds [aw](https://github.com/prettysmartdev/aw), my agent harness whose logic is entirely comprised of sandboxed, hot-swappable WebAssembly components. This means its network client, each tool, the agent loop, permission gates etc. each get narrow, auditable permissions to protect against bugs, model misalignment, and supply chain issues. Now you can have an extra layer of protection around the agent to prevent an additional class of attack vectors.

---

```sh
# install or upgrade
curl -s https://prettysmart.dev/install/awman.sh | sh
```

---

## Two kinds of sandbox

awman starts every session in a container or a microVM, with one boundary around the agent and every program it runs. How strong that is depends on the [runtime](../11-runtimes.md#choosing-a-runtime): Docker containers share the host kernel, while Apple Containers and the experimental builtin runtime use lightweight VMs on Mac and Linux with KVM. Everything inside shares the workspace, the keys and the network that the sandbox was given.

aw further divides up the harness inside. The model client, the tools, the approval gates, the input and output handlers, the main agent loop, etc. are each separate WebAssembly components. Each starts with no files, network, environment variables, shell, or programs. Using aw's manifest, you can grant what each one needs to do its job. If I grant any module a program or a shell, it runs natively outside Wasm, but inside awman's configured sandbox.

Here is aw v0.3 when the model tells a tool to read a key it wasn't granted, call a website, and start a shell. Only the model client was given the key, and the tool has no grants. Even when approval prompts are disabled (like with `--yolo`), they are denied by the Wasm sandbox and aw's grant system. The model client sent the key with its requests. The tool got nowhere (output trimmed):

```
env name = "ANTHROPIC_API_KEY": failed
  environment variable not found
http_get url = "https://example.com/": failed
  http request denied
run program = "sh", args = ["-c", "env"]: failed
  Error::NotAllowed("`sh` is not on this hook's process allowlist")
```

If you add those grants to its manifest entry, the same tool could read the key or start the shell, making the manifest the declarative access control layer. A container alone can't do that, because the tool and the key are in the same box.

I believe that sandboxing and granting each harness component is a worthy defensive design to prevent against a wide variety of issues. Simon Willison's [lethal trifecta](https://simonwillison.net/2025/Jun/16/the-lethal-trifecta/) shows an agent with access to private data, exposure to untrusted content and a way to send data out. An agent in a single container often has all of them. For each component, ask what it can read, who could steer it and where it can send things. A file tool needs the repository but no network. A web tool needs a few hosts but not the repository.

This design may not prevent every single possible permutation of agentic misalignment or supply chain attacks, but it is an additional layer to add to your agentic safety stack, and combining it with microvms helps me sleep better at night. It can't protect against everything of course; the workspace is writable by default, so a bad command can still wreck my checkout or change its Git history. A granted shell permission still has the agent's full rights, so if it's enabled be sure to understand its blast radius within the sandbox via network rules and mounted directories.

## Setting it up

[Install aw on the host](https://prettysmart.dev/agent-wasm) and run `aw init` to create a manifest. The default does not grant a shell. If the agent should be allowed to run commands or tests, add one yourself (or give the agent permission to edit its own manifest ask the agent to edit it):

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

The manifest decides how your agent is composed and what permissions it has, so awman finds any manifest that exists in a location the agent itself can access (such as in the repository) and asks for approval before launch. aw's own built-in manifest trust system also prevents unintentional manifest changes during or between sessions. `--yolo` disables aw's tool approval gates, but it never disables the Wasm sandbox, grant system, or manifest trust system. The [aw guide](../03-agent-sessions.md#aw-agent-wasm) covers the rest.

## Squad improvements

My awman squad is a group of agents handling recurring tasks, and it now sits [beside my projects in the TUI](../12-squad.md#squad-in-the-tui), with a refreshed dashboard. Each squad task now gets its own tab instead of requiring attaching/detatching in a single tab. I can quit the TUI while they work, and the tabs persist in the background with their terminal history when I reconnect.

## Docker Sandboxes support is removed

In the last post I said experimental Docker Sandboxes (`sbx`) support was re-enabled, but overall I've decided that `sbx` was not really designed to be orchestrated in the way awman needs, and it was causing quite a few workarounds and hacks to provide only partial support for awman's features. v0.16 removes sbx support in favour of awman's own builtin microVM runtime, which made `sbx` redundant anyways. Removing it makes the codebase much simpler, tests and releases faster, and eliminated a maintainance burden. awman now refuses an old `sbx` configuration until you pick another runtime:

```sh
awman config set runtime.kind builtin --global   # or docker, or apple
```

`builtin` needs an Apple Silicon Mac or Linux x86_64 with KVM. The [migration notes](../11-runtimes.md#migrating-from-docker-sandboxes) have the requirements for all three.

## Also in 0.16

There are new [ready-made images](../00-getting-started.md#start-from-a-ready-image) for Claude Code, Codex, OpenCode and aw. You can use them in your project's setup to avoid building images locally.

After a restart, the daemon now picks up queued work and continues workflows from their saved steps. Interrupted prompts are reported as lost by default.

---

Read the [release notes](../releases/v0.16.0.md#upgrade-notes) before upgrading, especially if you use `sbx` or have a custom agent named `aw`.

---

Source and issues at [github.com/prettysmartdev/awman](https://github.com/prettysmartdev/awman). More at [prettysmart.dev](https://prettysmart.dev). Feedback and contributions welcome.
