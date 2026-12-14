# Unreleased

## Improvements

- **Skill collisions warn instead of blocking.** Two skills with one name, or a skill folder in a repository, no longer stop a launch. awman warns, says which skill wins and how to change it. See [Skill collisions and warnings](../03-agent-sessions.md#skill-collisions-and-warnings).
- **Repository skill folders are no longer hidden.** Agents see your repositories as they are.
- **Project skills are not tied to `.claude/skills`.** awman uses `skills.setupDir`, then the folders the agent scans, then `.agents/skills`.
- **Pi example.** `awman new agent pi --from pi`, and custom agents can declare `settings.repo_skill_discovery`.

## Fixes

- Fixed a custom agent such as Pi being refused in a named project whose repository has `.agents/skills`.
- **Missing Git index under the builtin runtime.** An agent could intermittently be told that its repository had no Git index, and see every file reported as deleted and untracked, after the index was replaced on the host. The VM now looks the replaced file up again, and remembers names and attributes in mounted directories for at most one second instead of five. See [Sharing a checkout with the host](../11-runtimes.md#sharing-a-checkout-with-the-host).
- The TUI's Git summary and other status checks no longer rewrite your Git index in the background.
- When awman copies Git changes back after a workflow setup step or before pushing an API session, it now takes Git's lock files and replaces each file as a whole. It refuses to overwrite staging done in the meantime, and no longer leaves a partly written index. An existing `index.lock` now makes that publication fail with a message naming it. See [Workflows](../05-workflows.md) and [Pushing results](../09-api-and-remote-mode.md).
- A file creation that failed part way through in a builtin VM's mounted directory no longer deletes a file that was already there.

## Upgrade notes

- With primary-repository setup, `.claude/skills` no longer has special priority. If your project's skills live there and you use `codex` or `antigravity`, explicitly select it by setting `skills.setupDir` to `.claude/skills`.
- Queued project jobs are refused when the folder selected this way exists, which can include `.agents/skills`.
- A stale `index.lock` or `HEAD.lock` that earlier versions overwrote past now has to be removed before awman can publish to that repository.

---

[Back to contents](../contents.md)
