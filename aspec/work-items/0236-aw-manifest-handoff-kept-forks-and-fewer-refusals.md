# Work Item: Enhancement

Title: aw: hand over the approved manifest with `-m`, keep forks per worktree, and fewer refusals
Issue: https://github.com/prettysmartdev/awman/issues/236

## Summary:
- awman starts aw with `-m <admitted path>` and no longer writes an aw approval record. awman's own approval store, review, digest check and re-verification stay as they are. `--fork` then works in a container.
- New forks are kept per worktree. The user runs one by selecting it with `-m`; it is then reviewed like any agent-written input.
- An implied `--yolo` counts for aw, Cursor and OpenCode 2, and Squad runs exactly `exec workflow`'s manifest check.
- Profiles always keep the conversation and drop hook state with a message.
- The approval review is shorter and its messages name causes, files and remedies.
- Goals, in this order: the simplest implementation of aw within awman, and a predictable, low-friction UX. Each part removes what it replaces in the same PR, and the engine layer ends with less aw-specific code.
- Follow-up to [WI 0179](0179-aw-agent-wasm-builtin.md), whose decisions D1 (delivery through an approval record) and D2 (hook-state qualification) this replaces.

## User Stories

### User Story 1:
As a: user who lets aw edit its own manifest

I want to:
run `awman chat --agent aw` with `--fork`, have the fork kept, and get the flag that runs it again in the same worktree

So I can:
try a changed agent setup without changing the repository's `aw.toml`, and keep what worked.

### User Story 2:
As a: user who runs Squad tasks, dynamic workflows or API jobs

I want to:
use aw, Cursor and OpenCode 2 there like every other agent

So I can:
choose an agent without learning which routes accept it.

### User Story 3:
As a: reviewer of a repository manifest

I want to:
see what changed since I last approved it, and approve exactly what a launch refused

So I can:
answer quickly and not be asked again for a worktree of the same checkout.

### User Story 4:
As a: user of settings profiles

I want to:
keep every aw conversation, be told what was not kept, and get the command that resumes it

So I can:
continue later whichever hooks my manifest uses.


## Implementation Details:

The resulting rules are in `aspec/architecture/security.md` ("aw manifests", "Kept aw forks", "aw settings profiles", the aw paragraph of the `HostAgentPinger` exception, "Cleanup safety"), the user contract in `aspec/uxui/cli.md` ("The aw built-in") and the structure in `aspec/architecture/design.md` ("aw (agent-wasm) built-in"). This section records the design and its reasons. aw itself is not changed.

### Facts about aw v0.3.0

*Tested* was run, for the audit behind the issue or while building it, against a real aw v0.3.0 built from its tag, with its own components and fake model server and read-only bind mounts. *Read* was read in aw's source or docs.

| Fact | Evidence |
|---|---|
| With a read-only trust directory, the first manifest edit in fork mode fails with `AW0205 could not remove the approval of …-fork-1.toml`, "Nothing changed", exit 0 | Tested |
| aw clears and writes approval records when it forks (`crates/aw-command/src/fork.rs:117-118,159-174`) | Read |
| `-m`, no record, headless; the manifest tool asks for a new `http` grant: refused, `AW0230`, manifest unchanged | Tested |
| `-m`, no record, headless; the file tool overwrites `aw.toml` with a wider one: file written, no reload in that run, the next launch sees a changed manifest | Tested |
| Resume with `-m` naming the recorded manifest and `chosen: false` in `session.json`: starts unasked | Tested |
| Resume with no selector of a session whose manifest has no trust record and that was not started with `-m`: `AW0152`. A session started with `-m` resumes without one, unasked | Tested |
| `--fork` with a writable trust directory: `forked default.toml as default-fork-1`; the `.toml` and `.lock` pair exists and no trust record is written | Tested |
| For a manifest with a record only, aw compares referenced files (`reload.rs:627`, `trust.rs:362`) | Read |
| A fork is `manifests/<base>-fork-<n>.toml` plus `.lock`, with `n` counted per directory; fork mode on a fork kept elsewhere starts at 1 again | Tested (the numbering) |
| In a fork, relative hook, plugin and `fs` host paths and the lock's `source` strings are written out in full; `{cwd}`, `{home}`, `{add-dir}` stay | Tested |
| A fork runs from a read-only directory with its lock, selected by path, without writing | Tested |
| A fork in `manifests/` with no record runs unasked with `aw run <name>` | Tested |
| In a container the base name of a fork of the workspace's `aw.toml` is the name of its directory: `workspace-fork-1` | Tested |
| `session.json` is not updated when a session forks, and `--resume` runs the original (`crates/aw-engine/src/session.rs:669-677`) | Read |
| `-m`, interactive chat through a PTY; a widening change on disk, written from outside or by the agent's own file tool: aw prints `? The manifest changed. These changes widen what the agent can do: …` and `? Apply?  [y/N]` | Tested |
| The same with a change that only edits a comment or narrows access: reloaded without a question | Tested |
| `-m`; a changed `mcp.json` that a process hook names: not asked about. This is why awman mounts those files read-only | Tested |

### 1. Hand-off with `-m`

- New sessions and resume both get one awman-written `-m <admitted absolute guest path>`. User selectors are consumed by selection as before.
- Remove: the record and its type in `data::aw_manifest`, its private directory and read-only mount, the `AW_MANIFEST` literal, and the exception for that mount in the overlap check. aw's trust directory is part of the launch's ordinary private state.
- Keep: selection, snapshot, digest, review, store lookup, and the second snapshot immediately before runtime creation.
- Mount read-only, at their own guest paths, the files that a process hook reads: the `mcp.json` with servers of a plugin that may run programs, and a process-granted hook's `config.file`. The source is the file the launch already mounts, whose bytes the second snapshot has just compared. An input recorded as absent gets no mount.

### 2. Implied yolo and the shared Squad check

- Remove `strict_modes`, `yolo_authorized`, the policy check and the engine backstop. `mode_gap` then covers all agents: explicit `--auto`/`--plan` without an equivalent is refused, a defaulted `--auto` is "not applied" with the existing warning. It also covers an interactive OpenCode 2 session with `--model`, whose interface has no mode flags: an explicit `--yolo` is refused, an implied one is not applied, with the warning.
- The Dockerfile audit of `init`, `ready --refresh` and `project setup --audit` requests auto as a default, so it runs for aw, Cursor and OpenCode 2 instead of being skipped.
- Squad calls `exec workflow`'s `check_aw_before_images` before it builds its images; its own check is removed. Inspect-and-review becomes one call for the dynamic leader, the step factory and the prerequisites.

### 3. Kept forks

The owner chose "keep, select by hand": awman keeps a fork and prints how to run it, and nothing selects a fork by itself. This needs no index, no selection rule, no end-of-session review and no extra launch notices.

Store, under the data home:

```text
aw-forks/
  <worktree key>/            # mounted read-only at /opt/awman/aw-forks
    workspace-fork-1.toml
    workspace-fork-1.lock
```

- The worktree key is the SHA-256, in hex, of the execution worktree's resolved host path. For a launch without a worktree that is the checkout itself.
- At exit, on every route, each new `<base>-fork-<n>.toml` and `.lock` pair in the private copy is copied to the store through the bounded no-follow reads. Nothing else is taken: no plugins, components or trust records. A fork without a lock is not kept, with a message.
- awman assigns the kept name under a store lock: the next free number for that base. aw numbers from 1 in every fresh home.
- At most 20 forks per worktree; keeping another one drops the oldest.
- awman prints `aw: kept fork <name> for this worktree. Run it with --agent-flag=--manifest=/opt/awman/aw-forks/<name>.toml` (one token, so it can be pasted as printed).
- The store is mounted when the worktree has kept forks, outside the add-dirs. A kept fork selected with `-m` goes through the existing admission, review, `-m` and re-verification exactly like a workspace manifest: an interactive launch asks once, an unattended one fails `aw_manifest_untrusted` naming it.
- Resume: a session started on a kept fork records the store's guest path, which the resume check allows. A session that made a fork resumes the original, as in aw.
- Cleanup: `GitEngine::teardown_worktree` removes the forks of a worktree that awman removes. Those of a worktree removed with plain Git stay until the user deletes their directory. `awman clean` has no source for them.
- Possible later addition: automatic pick-up of the newest fork on a later `--fork` launch.

### 4. Profiles

- The export keeps the conversation and drops every `hooks/` directory. It reports the hook names, decoded and escaped. The component table, the manifest-derived hook map, the persisted reason field for it and the reason `aw_hook_state_unqualified` are removed. A profile written by an earlier awman that still has the field stays readable.
- Guest paths in the sanitizer come from the launch's guest home.
- The separate duplicate-key check and the check on `chosen` are removed.
- The prefix rule (at least eight characters, exactly one match, selected profile only) is in the profile lookup and applies to a provider whose profile holds history only, which is aw. Other agents still take the full ID.
- The exit lines are printed by the shared launch tail.

### 5. Approval review

- Layout: permissions and secret names first, then the other listed inputs, then the manifest line by line, digests last.
- The store (version 2) keeps per key the eight newest approved digests and the review text of the newest approval. The next review of that key shows the lines that differ, with a little context. Returning to inputs approved earlier does not ask again. Text that would take the store over its size bound is left out, and the next review is then shown in full.
- Migration: a version 1 file is read as one digest per key with no text and is rewritten as version 2 at the next approval, under the store lock. Reading never writes. An earlier awman leaves a version 2 file alone and treats its entries as not approved.
- What is part of the approval: every repository-level `agents.flags.aw` entry, not only the manifest, state, fork and add-dir flags. Repository-level `--fork` and `--add-dir` flags alone do not force an approval of a host manifest; a repository-level `env(AW_FORK)` overlay still does.
- The review summary and the missing-key warning also list names from plugin hook config and from `permissions.env`.
- A launch warns whenever the selected manifest has no complete lock. When a repository manifest has no lock, the first review says that the first run writes one and the next launch asks once more.
- `awman ready --agent aw` takes the launch's selectors and builds its run options through the same code as the launch. With `--branch` or `--pr` it creates a missing worktree, which the launch then reuses.

### 6. Messages

The exact texts are in `aspec/uxui/cli.md`. Every cause of `aw_manifest_uninspectable` is its own variant with its own text; a TOML error gives line and column only. Causes that come from the launch's layout or from another aw home or image home, not from a changed file, move there from `aw_manifest_changed`. Warnings are collected once per workflow run.

### 7. `ready` host check

`ping::allowed` returns the reason it declined, and `ready` shows the check as skipped. aw not installed on the host is shown the same way. What may be pinged, when and how is unchanged: one type, four triggers (aw only the first), the same greeting, environment policy and preflight.

### 8. Smaller changes

- `--approval ask` and `--approval allowlist` are accepted in agent flags while no yolo, explicit or implied, is in effect. The word after a long option is its value, whatever it says. A word left over is refused whatever it says: awman cannot tell which hook options are switches, and aw could read the word as a subcommand.
- `AW_STATE_DIR`, `AW_DATA_DIR` and the matching flags are refused only with a profile, in one place.
- A path is normalised before the check that it stays inside its mount. A path that leaves it is still refused. The `-m` selector may hold `..` anywhere, since aw gets the resolved path; a manifest's own hook and plugin paths, which aw resolves itself, only at their start.
- Left out: following symbolic links inside the user's aw home. It would need link support in the settings copier that all agents share, and extra guards. Links there are still refused.
- The aw automation adapter declares `done` as ready; the shared admission code asks the adapter.


## Edge Case Considerations:
- **Two sessions end at once in one worktree.** Names are assigned under the store lock; both forks are kept with different numbers.
- **The fork's original changed or was deleted.** The fork still runs; it does not depend on its original.
- **Another container home.** Forks hold full container paths. One made for another guest home is inspected like any manifest, and a path outside the launch's mounts is refused.
- **Kept but not approved.** An interactive launch that selects the fork asks; an unattended one fails naming it.
- **A fork that refers to files that no longer exist**, such as a plugin that was only in the private copy, is for the ordinary inspection and aw's own error.
- **A dropped or removed fork that a session recorded.** Resume is refused with `native_resume_unsupported`.
- **A worktree recreated at the same path** after plain Git removed it finds the earlier forks. They run only when selected, and approval is bound to their digest.
- **awman is killed.** The private copy is not harvested; its fork is lost with it, as the conversation of a run without a profile is.
- **The store cannot be written.** The session's result stands and a warning says that the fork was not kept.
- **Read-only workspace.** Forks are kept as usual; the workspace is not written.
- **A file mounted read-only** (`mcp.json`, `config.file`) cannot be edited by the agent during the session. The user edits it on the host and approves the change at the next launch.
- **More than eight worktrees with different manifests** ask again for the oldest digest.
- **Plugins or a lock added by the first run** change the digest once; this applies to any unlocked hook, not only to `[[plugin]]`.
- **Windows.** awman cannot inspect aw manifests there, so aw launches are refused as today.

## Test Considerations:

Follow `aspec/devops/testing.md`: behaviour at the lowest useful tier, the real aw only in the boundary and guest tiers. A missing engine or pin is blocked evidence, never a pass.

Boundary and guest journeys with the real aw (`tests/boundary/support/aw_journey.rs`):
- **Fork, kept and run again.** A session with `--fork` edits its manifest in a real container; the fork and its lock are in the store, the line that says how to run it is printed, and nothing is in the host aw home. After approval a new container runs the fork selected with `-m`; without `-m` the original runs, also with `--fork`.
- **Resume with `-m`** in a new container starts without a question, for an ordinary manifest and for a session started on a kept fork.
- **Widening edit, headless.** The manifest tool's request is refused and aw prints `AW0230`; the manifest is unchanged.
- **Widening change on disk, interactive.** aw shows the change and asks. The hand-off without a record depends on aw doing this, so a failure here is a finding for the design, not a test to adjust.

Component and contract tests:
- Delivery: one `-m` on every route and on resume, no trust mount, no `AW_MANIFEST`, referenced process files mounted read-only, a change between review and creation refused naming the file.
- Squad and `--dynamic` launch aw with an implied yolo, and both refuse an unapproved manifest before any image is built, through the same function.
- The Dockerfile audit of `init` and `ready --refresh` runs for aw, Cursor and OpenCode 2 with the "not applied" warning; an explicit `--auto` is still refused.
- Approval store: a version 1 file still approves its digest and becomes version 2 at the next approval; a newer version is preserved; several digests per key; the changed-lines review.
- Kept forks: names under concurrency, missing lock, unsafe entries, cap, the printed line, the mount only when forks exist, review on selection, unattended refusal that names the fork, resume of a session started on one.
- Cleanup: a worktree teardown removes its forks.
- Profiles: a session with state from any hook is kept and the hook named; a non-default guest home; prefixes that are too short, unknown or ambiguous; the exit lines.
- Messages: one test per `aw_manifest_uninspectable` cause, including that a TOML error shows no content; the missing-key warning once per workflow run and on unattended routes.
- `ready`: skipped check with its reason, `AW0xxx` code on failure, and approval with the launch's agent flags, overlays and worktree.
- Smaller changes: `-m ../x.toml`, `..` inside a manifest's own path, leftover words and option values in agent flags, `AW_STATE_DIR` with and without a profile, a second automation task after `done`.

Update `ci/acceptance-matrix.toml` and the suites that asserted the removed behaviour.

## Codebase Integration:
- Follow established conventions, best practices, testing, and architecture patterns from the project's aspec.
- Layer 0 owns the approval store and the fork store; Layer 1 the snapshot, hand-off, mounts and keeping of forks, and never prompts; Layer 2 the one review and its texts; Layer 3 renders. No frontend or route gets aw-specific behaviour.
- The fork store reuses the existing private-file, bounded no-follow and confined-removal helpers.
- Agents run only in containers or microVMs. The `HostAgentPinger` exception is neither widened nor given another trigger.
- Kept forks were built in the simpler form above, and links in the aw home were left out, because the full versions cost more than they are worth against the two goals.

## Documentation

After implementation is complete, update user-facing documentation in `docs/` to reflect the current state of the tool:

- `docs/03-agent-sessions.md` ("aw (agent-wasm)"): permission modes, forks, profiles and resume, `ready`, troubleshooting; a host aw install is one way to create a manifest, not a requirement; `-m` passes the manifest.
- `docs/04-security-and-isolation.md`: the approval and its store, kept forks, the host check.
- `docs/12-squad.md`: Squad can use aw with an approved manifest.
- Correct what does not match the code today: `chat`, `exec prompt` and workflows ask for approval too, not only `ready`; pulled worker jobs always pass `--yolo` or `--yolo=false` explicitly; a missing complete lock with a read-only workspace is a warning, not a refusal; the second approval after a first launch applies to any unlocked hook, not only to `[[plugin]]`.
- Regenerate `docs/14-command-reference.md` from the catalogue for the new `ready` options.
- Describe current behaviour only; no work-item-specific docs.

See `AGENTS.md` for more guidance on documentation standards.
