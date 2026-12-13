# Unreleased

## Fixes

- **Missing Git index under the builtin runtime.** An agent could intermittently be told that its repository had no Git index, and see every file reported as deleted and untracked, after the index was replaced on the host. The VM now looks the replaced file up again, and remembers names and attributes in mounted directories for at most one second instead of five. See [Sharing a checkout with the host](../11-runtimes.md#sharing-a-checkout-with-the-host).
- The TUI's Git summary and other status checks no longer rewrite your Git index in the background.
- When awman copies Git changes back after a workflow setup step or before pushing an API session, it now takes Git's lock files and replaces each file as a whole. It refuses to overwrite staging done in the meantime, and no longer leaves a partly written index. An existing `index.lock` now makes that publication fail with a message naming it. See [Workflows](../05-workflows.md) and [Pushing results](../09-api-and-remote-mode.md).
- A file creation that failed part way through in a builtin VM's mounted directory no longer deletes a file that was already there.

## Upgrade notes

- A stale `index.lock` or `HEAD.lock` that earlier versions overwrote past now has to be removed before awman can publish to that repository.

---

[Back to contents](../contents.md)
