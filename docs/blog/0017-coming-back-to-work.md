# awman 0.16: coming back to work

I want to leave a task running, close my terminal, and come back knowing what happened. That gets harder when several agents are working at once: one is building an image, another needs attention, and a third finished while I was away.

---

```sh
# install or upgrade
curl -s https://prettysmart.dev/install/awman.sh | sh
```

---

## Put my squad beside my projects

My squad is a group of agents that watches for conditions and tackles recurring work. In 0.16 it has a permanent place in the TUI's project strip. I can switch from my own project to the Squad dashboard, see the task cards, and open the workflow tabs for runs in progress.

Those tabs have the same terminal windows, workflow overview and control board as a workflow I started myself. Image builds show their progress on the dashboard before the agent is ready. I no longer have to guess whether a quiet task is preparing its environment or doing nothing.

```sh
awman squad
awman squad add --interview
```

The tabs belong to the daemon. Another TUI sees the same runs, and reopening the TUI restores them with recent terminal output. Quitting leaves the work running. Closing a running task's tab stops it for everyone, which is a distinction I want to be clear before anyone relies on it.

## Know what survived an interruption

A lost connection and a stopped daemon need different recovery. After a daemon restart, awman keeps recorded results and can continue workflows from saved steps. It first makes sure the interrupted command's containers are gone. If the runtime cannot confirm that, the affected session waits while other sessions carry on.

I don't want an interrupted prompt silently repeated over files its agent already changed. Prompts and automation therefore report lost execution by default. The API documents which commands queue again and how to choose a restart policy.

For work that needs to move between sessions, the local-owner API now offers workspace snapshots and owner leases. A snapshot captures files in hidden Git refs in the repository, and another session can start from it. Hidden refs are still readable by anyone with repository access, so this is a way to preserve work, not a place to hide secrets.

## Spend less time preparing and cleaning up

I still want a project-specific environment when a task needs one. For a first session, though, published default images give me a shorter path: choose an agent image, pin its digest, and use it in the project's setup. Release tags stay fixed; `nightly` follows passing builds. The [getting-started guide](../00-getting-started.md#start-from-a-ready-image) covers each runtime.

The new `aw` built-in is another choice for those sessions. It uses a manifest I supply and only the provider keys I explicitly grant. Repository manifests need review before launch, including their local dependencies.

When old runs accumulate, I can inspect cleanup across installed runtimes:

```sh
awman clean --dry-run
```

The preview explains what is removable and what stays because it is active, resumable or cannot safely be identified. That explanation matters more to me than a large reclaimed-space number.

---

This release also removes Docker Sandboxes support and handles several disk-full, cancellation and reconnect failures. Read the [release notes](../releases/v0.16.0.md) before upgrading, especially if you use `sbx` or keep a daemon running between upgrades.

---

Source and issues at [github.com/prettysmartdev/awman](https://github.com/prettysmartdev/awman). More at [prettysmart.dev](https://prettysmart.dev). Feedback and contributions welcome.
