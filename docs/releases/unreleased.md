# Unreleased

## Changes

- The prerelease web app and its browser-only daemon features have been removed. `awman link` no longer approves browser codes (`awman link web-…` now fails with an explanation); `awman link <server-url>` still links a work server. The daemon API routes that only the web app used are gone: `/v1/browser-links*`, `/v1/browsers*`, `/v1/browser-tickets`, `/v1/browser-reauth/*`, `/v1/engine/launch_contexts*`, `/v1/engine/catalogue` and `/v1/engine/prompts`, with their capabilities and the `browsers.*` and `launch_contexts.*` actions of `awman daemon api`. See the upgrade notes for existing `loopback` listener configuration.

## Fixes

- **Missing Git index under the builtin runtime.** An agent could intermittently be told that its repository had no Git index, and see every file reported as deleted and untracked, after the index was replaced on the host. The VM now looks the replaced file up again, and remembers names and attributes in mounted directories for at most one second instead of five. See [Sharing a checkout with the host](../11-runtimes.md#sharing-a-checkout-with-the-host).
- The TUI's Git summary and other status checks no longer rewrite your Git index in the background.
- When awman copies Git changes back after a workflow setup step or before pushing an API session, it now takes Git's lock files and replaces each file as a whole. It refuses to overwrite staging done in the meantime, and no longer leaves a partly written index. An existing `index.lock` now makes that publication fail with a message naming it. See [Workflows](../05-workflows.md) and [Pushing results](../09-api-and-remote-mode.md).
- A file creation that failed part way through in a builtin VM's mounted directory no longer deletes a file that was already there.

## Upgrade notes

- An existing global `daemon.network.listeners.loopback` config block loads with one warning and is ignored; it does not start a listener.
- A custom listener with the removed `loopback_http` transport is ignored the same way, as is `allowedOrigins` on any listener. awman drops these entries the next time it writes the global config, and the listener name `loopback` stays reserved.
- The daemon deletes the web app's leftover `$HOME/.awman/daemon/browser_grants.json` and `launch_contexts.json` when it starts.
- A stale `index.lock` or `HEAD.lock` that earlier versions overwrote past now has to be removed before awman can publish to that repository.

---

[Back to contents](../contents.md)
