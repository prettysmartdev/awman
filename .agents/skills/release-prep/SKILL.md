---
name: release-prep
description: Prepare awman for a new release. Updates version numbers, docs, getting-started, release notes, and blog post, then hands off to the one release command. Does NOT run it.
---

# awman Release Prep Skill

Use this skill when the user asks to "prepare for release vX.Y.Z", "bump the version", or "get ready to release".

## What this skill does

1. Determine the new version from the user's request (e.g. `v0.3.0`)
2. Create or resume the `release/vX.Y.Z` branch before changing release files
3. Identify what changed since the last release (git log, new work items, new features)
4. Update all version numbers
5. Update documentation to reflect new features
6. Review and refresh the status-dashboard tips
7. Write release notes
8. Write a blog post

Do **not** run `make release` or push any tags. Stop with the prep committed; the maintainer runs `make release-doctor VERSION=vX.Y.Z EXERCISE=1` (with the same `LINUX_HOST` selection as the release) on the release Mac, fixes anything it reports, then runs the one release command.

If a required guest fixture in `ci/gates.toml` is still pending, hand off
`make fixtures-pin` first. It dispatches the Fixtures workflow, which publishes
an immutable fixture tag and release, verifies both architectures and commits
their pins. Release prep does not run that publication command.

Before editing, start from a clean, synchronized `main` checkout and create
`release/vX.Y.Z`, or resume that existing branch. Commit all release prep
changes on that branch (or on `main`). Do not push, open a PR or merge: the
maintainer's single `make release` command pushes the commit, builds and
validates it, lands it on `main` unchanged and publishes. Release prep is the
only manual preparation, and it is part of the timed release, so keep it
routine: the version, `Cargo.lock`, docs and `docs/releases/vX.Y.Z.md` must be
committed, consistent and free of placeholders, or the command stops in
preflight (`version-mismatch`, `notes-missing`, `dirty-checkout`). The full
procedure is in `aspec/devops/release.md`.

Before changing versions, notes, docs or blog material, persist the release
decision in the existing release state store:

```bash
make release-decide VERSION=vX.Y.Z
```

Equivalent xtask form: `cargo xtask release decide --version vX.Y.Z`.

For an explicitly supplied decision time, use
`make release-decide VERSION=vX.Y.Z DECIDED_AT=2026-12-10T10:00:00Z`. The
helper prints the hand-off command. Keep its `DECIDED_AT` value byte-for-byte
for every invocation and generation; the stored first value wins and a
contradictory replacement is refused. If the decision was not recorded before
preparation, do not reconstruct it from notes or timestamps:
decision-to-publication remains unavailable.

---

## Step 1: Record the decision, then gather context

Run `make release-decide VERSION=vX.Y.Z` first, before preparation. Keep the
printed `DECIDED_AT` with the release hand-off. This records timing identity;
it takes no release lock and starts no release attempt.

Run these in parallel:

```bash
# What changed since the last tag?
git log $(git describe --tags --abbrev=0)..HEAD --oneline

# What is the current version?
grep '^version' Cargo.toml

# What work items were implemented? (high-numbered ones are recent)
ls aspec/work-items/ | sort -r | head -10
```

Also read:
- `docs/releases/` — understand the format of prior release notes
- `docs/blog/` — understand the blog post style (first-person, problem-driven, no buzzwords)
- `README.md` — check if new commands or features need to be added
- `docs/00-getting-started.md` — check if new workflow steps need to be covered
- the relevant numbered doc under `docs/` (e.g. `docs/07-configuration.md`) — verify new subcommands/config fields are already documented (usually they are; added alongside the code)

---

## Step 2: Bump the version

**`Cargo.toml`** — the source of the awman version:

```toml
version = "X.Y.Z"   # was the old version
```

Also update the explicit package version in `crates/awman-wsp/Cargo.toml`.
Keep fixed tooling versions (`xtask` and `awman-test-support`) unchanged.
Then refresh the root `Cargo.lock` so the path dependencies record the new version.

```bash
cargo update --workspace
```

Commit `Cargo.toml` and `Cargo.lock` with the release prep changes.

---

## Step 3: Update README.md

**Writing about squad:** squad is a *group of agents the reader owns*, not a daemon or a scheduler. Write "your squad is a group of agents that…", "create a squad to automate your work", "create a new task for your squad to tackle" — never "squad is a background daemon" or "automate work with squad". "squad daemon" stays only in lifecycle, auth, and API-conflict material (`squad start`/`stop`/`logs`, `AWMAN_SQUAD_KEY`), where it names the literal process and matches the literal error text a reader will hit.

Check for any new top-level commands or major features that aren't mentioned. The README has a "Commands" section — add new subcommands there. Keep it brief: one line per command.

If the feature is significant enough to have its own section (like `awman claws` got in v0.2), add one. Otherwise, a line in the commands table is enough.

---

## Step 4: Update docs/00-getting-started.md

The getting-started guide covers the first-time user workflow. Add any new commands that a new user would encounter in their first session. Skip internal implementation details; focus on workflow.

Common additions:
- New subcommands with a brief example
- New flags on existing commands that change the workflow
- New monitoring or status tools

---

## Step 5: Verify the numbered docs under docs/

The numbered guides (`docs/01-concepts.md` through `docs/15-parallel-workflows.md`) are usually kept up to date alongside the code. Verify that new subcommands or config fields are documented in the relevant one. If anything is missing, add it following the existing pattern:

```markdown
### `awman <command> [flags]`

Brief description of what it does.

**Flags**

| Flag | Values | Default |
...

**Examples**

```sh
awman <command>
```
```

---

## Step 6: Review and refresh the tips

The status dashboard shows one random tip from `TIPS` in `src/command/commands/status_tips.rs`. If that file has moved (for example to `src/command/commands/agents/tips.rs`), find it with `grep -rn "pub const TIPS" src`. Tips are a cheap way for users to discover features, so review the whole list every release:

1. **Remove or fix stale tips.** Check each tip against the current command surface (`docs/14-command-reference.md`), TUI keybindings (`docs/02-using-the-tui.md`), and the other numbered docs. Pay particular attention to keybindings, defaults (intervals, timeouts, ports), supported agents and runtimes, and anything renamed or removed since the last release.
2. **Add tips for what's new.** Each user-visible feature, command, flag or keybinding in this release (from Step 1) should get at least one tip if a user could benefit from discovering it. Put each tip in the matching topic group in the list.
3. **Keep the list comprehensive.** Every top-level command should be covered. Review the separate TUI key tips in `src/frontend/tui/tips.rs` too; keep interface keys out of the shared command tips.
4. **Follow the tip style:**
   - One sentence describing what the user can do, not how it works internally.
   - Wrap commands, flags and paths in backticks, starting with `awman` (for example `` `awman clean --dry-run` ``).
   - 100 characters or fewer.
   - No duplicates.
   - Follow the squad wording rules in Step 3.
5. **Run the tips tests:**

```bash
cargo test --lib tips
```

The current tips tests cover footer selection and rendering. Separately check
tip lengths and duplicates, and verify every named command and flag against
the `CommandCatalogue` or generated command reference; do not treat a passing
footer test as command validation.

---

## Step 7: Write release notes

Create `docs/releases/vX.Y.Z.md`:

```markdown
# Release vX.Y.Z

## Features

- **Feature name**: one or two sentences explaining what it does and why it matters.
  - Sub-bullet for sub-commands or options if relevant.

## Improvements

- **Improvement name**: what changed and why it's better.

## Fixes

- Fixed <symptom> in <context>.
```

Keep it factual and brief. No marketing language. Focus on what a developer using awman would care about.

---

## Step 7b: Check the builtin state upgrade path

If `WORKER_PROTOCOL` in `src/data/builtin_runtime.rs` differs from the one in the previous release tag, builtin state written by that release can only be upgraded in place if its protocol is listed in `UPGRADABLE_FROM` (same file). Compare:

```bash
prev=$(git describe --tags --abbrev=0)
git show "$prev:src/data/builtin_runtime.rs" | grep -nE 'define_builtin_runtime_version!|WORKER_PROTOCOL'
grep -nE 'define_builtin_runtime_version!|WORKER_PROTOCOL|UPGRADABLE_FROM' src/data/builtin_runtime.rs
```

If the protocol changed, verify the migration supports the previous release's
exact protocol before adding it to `UPGRADABLE_FROM`. An allowlist entry alone
does not prove migration. Also inspect the published predecessor pinned in
`ci/gates.toml`; it may be older than the latest tag.

The manifest's `artifact-upgrade-policy` suite checks the policy retained in
the exact executable. The release's required macOS `artifact-signed-boot`
check also boots and upgrades state from its pinned predecessor. These checks
need the declared native capabilities and published bytes; follow
`aspec/devops/testing.md` and `aspec/devops/release.md`. Release notes cannot
waive a required upgrade check. If the previous protocol cannot be determined
or migrated, report that as a blocker instead of claiming compatibility.

If the protocol did not change, no allowlist edit is needed; the release still
runs its required native upgrade check.

---

## Step 8: Write a blog post

Create `docs/blog/NNNN-slug.md` where NNNN is the next number after the last post.

**Style guide** (derived from existing posts):
- First-person narrative ("I built this...", "I've been wanting...")
- Open with the problem or itch, not the solution
- Explain *why* the feature matters before explaining *what* it does
- Focus on the improved workflows, problems solved, and benefits to security that the tool brings rather than how it works internally
- Show examples with code/shell blocks (or screenshot placeholders for the human to fill in later, don't try to do ASCII art). Keep placeholders inside an HTML comment — see the blog-post skill — so the docs link check does not flag an image that does not exist yet
- No buzzwords ("revolutionary", "game-changing", "seamless", "robust")
- No fluff ("In this post I will...", "I'm excited to announce...")
- Inlcude a quick blurb on how to install the tool in the first 1/3 of the post (the curl|sh version)
- End with a pointer to the GitHub repo and prettysmart.dev website, not a long call-to-action paragraph. Mention that feedback, issues, contributions, etc are welcome.
- Length: 400–600 words. If it's longer, you're over-explaining.

Header format:
```markdown
# awman X.Y: Short title

<short intro>

---

<quick install>

---

<main body>

---

<short outro and links>

```

---

## Checklist

Before finishing, verify:

- [ ] Workspace and explicit WSP package versions updated
- [ ] Root `Cargo.lock` updated with `cargo update --workspace`
- [ ] `README.md` reflects new commands/features
- [ ] `docs/00-getting-started.md` covers new workflow steps
- [ ] relevant numbered doc(s) under `docs/` document new subcommands/config fields (check, don't assume)
- [ ] Status-dashboard tips reviewed: stale tips fixed, new features covered, `cargo test --lib tips` passes
- [ ] `docs/releases/vX.Y.Z.md` created
- [ ] Builtin protocol compatibility checked against the previous tag and the manifest's pinned predecessor; migration blockers reported, with no release-note waiver
- [ ] Required guest fixtures have published pins; if one is pending, the maintainer runs `make fixtures-pin` before `make release`
- [ ] `docs/blog/NNNN-slug.md` created
- [ ] Hand-off tells the maintainer to run `make release-doctor VERSION=vX.Y.Z EXERCISE=1` on the release Mac, with the same `LINUX_HOST` selection as the release, and get it passing before `make release`
- [ ] `make release` and `make release-doctor` NOT run, and nothing pushed or tagged (the maintainer does that separately)

## Hand-off

When every box above is checked, tell the maintainer to run, from this checkout
on the Apple Silicon release Mac, first the exercised doctor (see
[Release doctor](#release-doctor-required-run-by-the-maintainer)) and, once it
passes, the release:

```bash
make release-doctor VERSION=vX.Y.Z EXERCISE=1
make release VERSION=vX.Y.Z DECIDED_AT=<exact value printed by release-decide>
```

Add `LINUX_HOST=user@host` to both commands to require the Linux Docker
Sandboxes smoke as well (blocked until
[#154](https://github.com/prettysmartdev/awman/issues/154) is done), and then
keep it on every resume. Without it, the saved Linux host (a new clone
needs `LINUX_HOST` once, or `git config --local awman.release.linuxHost`) serves
only the KVM and Docker checks. After a release, report its timing as described
in `AGENTS.md`, using `make release-timings` over the whole state root (add
`JSON=1` for per-job detail) and `make release-status VERSION=vX.Y.Z`. Label
each component measured, source-observed, estimated or unavailable. Do not add
overlapping phases; report elapsed-to-stop and recovery on failure, and never
claim a verified finish without its receipt. Cohorts are separate by release
kind and SBX selection; below ten eligible samples p50/p95 are `UNMEASURED`.

### Release doctor (required, run by the maintainer)

Before `make release`, the maintainer must always run the exercised doctor on
the Apple Silicon release Mac, from this checkout, with the same Linux host
selection the release will use:

```bash
make release-doctor VERSION=vX.Y.Z EXERCISE=1                      # saved Linux host: KVM and Docker
make release-doctor VERSION=vX.Y.Z LINUX_HOST=user@host EXERCISE=1 # also Linux Docker Sandboxes
```

Passing `LINUX_HOST` explicitly selects the Linux Docker Sandboxes check. That
check blocks as `pin-pending` until a Linux predecessor is pinned and cached on
the host ([#154](https://github.com/prettysmartdev/awman/issues/154)), so until
then use the first form and leave `LINUX_HOST` off `make release` as well. The
saved host (`git config --local awman.release.linuxHost`) still serves the KVM
and Docker checks.

The read-only default only inspects and reports `NOT EXERCISED`; it can miss
problems such as a signed-out `sbx` account that would otherwise stop the
release in admission. `EXERCISE=1` runs the real bounded operations (container
lifecycle, KVM access, SBX kit build and, when selected, Linux SBX OCI export)
with verified cleanup. Fix everything it reports, rerun it until it passes, and
only then run `make release`. Add `REPAIR=1` only when the doctor's own output
recommends it.

The SBX kit-build exercise runs the pinned predecessor from
`[previous_release.*]` in `ci/gates.toml` with `runtime.kind=sbx`. If the doctor
reports that the predecessor itself refuses sbx, the pin is wrong, not the
host: move it to a published release that supports sbx.

Do not run doctor yourself: it must run on the release Mac against the real
hosts, and its result is a readiness check, not release evidence. Hand the
command to the maintainer with the `make release` command and say it comes
first.

Do not run `make release` yourself. Resume by default with the same version,
exact `DECIDED_AT`, and selected `LINUX_HOST`. Use one `SUPERSEDE=1` only after
a source or kit change requires a new generation. Transient infrastructure
stops retain the same generation and must not trigger repeated supersedes.
