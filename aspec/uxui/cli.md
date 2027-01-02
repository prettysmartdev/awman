# CLI & TUI UX Standards

Binary name: `awman`
Install path: `/usr/local/bin/`
Storage location: `$HOME/.awman/`

This document is the authoritative specification of `awman`'s interaction
design: the conventions every command, flag, prompt, and dialog follows,
across every frontend. It does not enumerate commands or flags — that
surface is generated from `CommandCatalogue`
(`src/command/dispatch/catalogue.rs`) into `docs/14-command-reference.md`,
which can never drift from the code because it is the code, rendered.
Anything below applies to the whole surface; nothing below names a specific
command or flag.

## Design principles

- **Single binary, two modes.** `awman` with no arguments launches a
  Ratatui TUI. `awman <subcommand> …` runs one command and exits, with
  output on stdout/stderr.
- **Catalogue-driven.** Every command, subcommand, flag, default, and
  argument lives in `CommandCatalogue`. Frontends (CLI, TUI, API) project
  from it; none of them hard-codes a command name, flag name, or default —
  see the module-level doc on `src/command/dispatch/projections/`. A
  convention that can't be expressed as catalogue data (a flag's kind,
  default, `implies`/`conflicts_with`, or frontend visibility) doesn't
  belong in a frontend either; it belongs in a new catalogue field.
- **Runtime isolation.** Every agentic operation runs inside an isolated
  container or the builtin Linux microVM. The host never executes agent code
  directly — see `aspec/architecture/security.md`.

## Naming and casing

- Long flag names are lowercase, kebab-case, and describe the value or
  toggle, not the implementation (`--skip-verification`, not `--no-tls-chk`).
- A single-character short alias is reserved for flags common enough to
  type constantly (non-interactive mode, skip-confirmation, follow-logs).
  A short alias is never reused for a different meaning on a different
  command.
- A boolean flag is presence-only: `--foo` sets it, its absence doesn't;
  there is no `--foo=true`/`--foo=false` form.
- A value that repeats is a repeatable flag (`--foo a --foo b`), never a
  single flag with a delimited list — delimiters force the frontend to own
  parsing rules the catalogue can't express as a value kind.
- An enum-valued flag's accepted values live in the catalogue as data (its
  `FlagKind::Enum` payload) and are rendered wherever the flag is
  documented or completed; they are never duplicated as a string in a
  frontend or in prose here.

## Positional vs. flag

- A required, identifying value (a path, a name, a number the command
  can't run without) is a positional argument.
- Everything else — toggles, overrides, output shaping — is a flag, always
  optional at the catalogue level even when a command's own validation
  requires it in practice (so the same flag can be optional for one
  subcommand and required for another without two catalogue entries).

## Cross-cutting flag behavior

- `--json` always implies non-interactive mode: a machine-readable output
  mode can never block on a prompt. Any flag that changes output shape for
  scripting implies the same.
- Non-interactive mode suppresses every prompt. Where a prompt would have
  supplied a required decision and none was given, the command refuses
  with a usage error instead of guessing or blocking on stdin.
- A flag that forces one outcome and thereby makes another flag's request
  impossible to honor is declared as a conflict (`conflicts_with`) rather
  than silently overridden; a flag that forces a prerequisite on for
  correctness is declared as an implication (`implies`) rather than
  silently required.

## Editing existing artifacts (`edit`)

`edit` is a grouping parent with four leaves — `spec`, `workflow`, `skill`,
`agent` — each taking one required positional `ref`. It only changes
artifacts that exist; creation stays under `new`. There is no `specs`
command and no alias for the retired spec-amendment subcommand.

- **Flags.** Every leaf has `--amend`, `--prompt`, `--headless`
  (`-n`), `--json` (implies headless), and the shared agent launch flags
  (`--agent`, `--model`, `--overlay`, `--agent-flag`, `--auto`, `--yolo`).
  Host Docker access is `--overlay 'docker()'`. `workflow`, `skill` and `agent` also take `--global`.
  `--plan` is not offered.
- **Usage rules.** A headless edit requires `--prompt` unless `--amend` is
  set. An empty `--prompt` is treated as absent.
- **Target resolution** happens before anything launches or is copied.
  Workflows, skills and agents resolve in the repo first; `--global` selects
  the personal store; a miss that would hit in the other scope names the flag
  to use. Ambiguous names list candidates. A path outside the allowed roots,
  a symlink escaping its root, and first-party agents are refused (first-party
  agents are read-only). Work items accept every reference form in the grammar
  below, resolve strictly against the owning provider, and refuse inline items.
- **Persistence** follows where the target lives: in place through the
  `/workspace` mount for artifacts in the checkout; a staged copy under the
  repo context (`scratch/edit/<id>/`) published per file afterwards for
  global, library or out-of-checkout artifacts; a synced draft for remote
  work items, saved while the agent runs. Only the artifact's own files are
  published; other files the agent created are reported, not saved.
- **Outcome rule.** Success requires the agent to exit 0 and the save and
  validation to succeed; an edit with no changes succeeds. When both fail,
  the error reports both. Cancellation is not rollback: whatever was
  written or uploaded remains, and what is on disk is saved. Drafts kept
  after a failed save are retained and their paths reported. An in-repo edit
  that leaves an invalid artifact is left as written with the problems
  listed.
- **Trust.** Editing an agent definition never approves, builds, or runs it;
  the changed definition is pending approval until `ready --agent` reviews it.
- **Amendment** applies uniformly to every kind. Interactive agents clarify
  uncertain findings with the user; headless agents report uncertainty without
  making speculative changes.

## Creation and editing agent sessions

`new spec|workflow|skill|agent` and `edit spec|workflow|skill|agent` use an
agent to author the selected artifact. For a remote work item, the agent edits
a private issue-body draft and awman publishes it while the agent runs. The
only built-in authoring questions are simple title/name, type and summary
inputs. There is no workflow step builder, skill body editor, direct
issue-creation shortcut or `--interview` flag. Interactive `edit spec …
--amend` is the interview. Scaffolding establishes the target and its format;
it is never a successful alternative to running the agent. Headless and JSON
sessions remain supported, with explicit inputs replacing questions.
Skill-library pulls remain import operations and do not launch an authoring
agent.

`awman new skill --project` is a boolean current-scope assertion with no argument,
distinct from other commands' `--project <name|id>` selector. It neither selects nor
infers a project and is not a project-selector route. It conflicts with `--global`,
`--pull`, `--pull-all` and `--subdir` through normal argument validation. Without a
current named project it errors before authoring side effects, explaining that a current
named project with project-owned settings is required and suggesting opening one or
omitting the flag. With primary-repository-owned settings it names the setup source,
explains the requirement, and suggests omitting the flag to author in the selected
primary repository or using a project with project-owned settings; it never switches mode.
With project-owned settings it runs the existing authoring agent and writes
`$projectdir/.awman/skills/<name>/SKILL.md` via the admitted writable guest path.
For example: `awman new skill --project --title "Review changes" --prompt "Describe the project's review conventions"`.
Validate scope before questions, image preparation, seed creation or agent start; retain
project pinning and authorization and revalidate membership and setup under leases before
writing. Stale scope is an error, never a fallback. Reuse the existing safe destination,
seed, authoring, existing-name refusal, cancellation and rollback contracts, preserving
modified user or agent content on failure. The agent runs in the supported container or
microVM boundary. Unflagged creation, `edit skill`, title/prompt and interactive/headless
behavior, and existing frontend and API availability remain unchanged. Subsequent ordinary
launches deliver authored skills and helpers read-only at native depth.

For creation, `--title` and `--prompt` supply the title/name and summary;
`new agent` takes its name positionally. Headless creation requires these
inputs, except that a spec seeded with `--work-item` can use the source title
and body. `--kind` supplies the work-item type; headless specs default to Task.
All new/edit authoring commands accept `--yolo` and pass it through the normal
agent launch policy. It selects that agent's configured most-permissive mode;
it does not bypass awman's mount scope or definition trust checks.
`new agent --from` is a session seed, not a copy-only operation, and never
records approval. Creation refuses existing files; it has no overwrite mode.
Local spec creation requires its configured directory to remain inside the
mounted repository; it never writes an inaccessible seed outside that scope.

Agents publish their status through the same container
feed as `chat` and `exec prompt`, including remote work-item draft sessions.
Tabs and container windows show reported status and use the usual silence
fallback when an agent does not report. Creation and editing prompts constrain
which files may change but do not suppress the agent's completion summary.

## TUI live container windows

Every live window (stdio or ACP body, maximized or minimized) is presented by
one policy from the metadata Layer 2 publishes for the launch it shows:

- Title: the configured agent name, or the setup/teardown step title; then the
  isolation of that launch's runtime: `(containerized)` (docker, apple),
  `(microvm)` (builtin). ACP is a separate `[ACP]`
  indicator, never a runtime label. Unknown facts stay visibly unknown (`agent`,
  no isolation label) and are never filled from the previous launch or the
  viewer's configuration.
- Colour: that launch's reported status only — working blue, done/idle green,
  blocked yellow, error red, no report green.
- Stuck (`⚠`) and countdown (`Yolo in Ns`) are indicators, not colour
  overrides. In narrow frames the reported state takes priority.

This supersedes the fixed purple ACP window of WI 0104 and the stuck/countdown
colour overrides on minimized bars of WI 0096. ACP also has no special tab or
execution-window colour. Tab colour precedence (including the stuck and
countdown tab colours) is unchanged.

## Work item reference grammar

Commands that accept a work item use the shared `--work-item <REF>` flag,
with `-w <REF>` as its short alias on every command that supports it.
The value is a single reference, not a comma-separated list. Its grammar is:

- A bare value, resolved using `workItems.source` (`local`, `github`, `linear`,
  or `http:<provider-name>`). Under the Linear source, a bare numeric value
  such as `42` is invalid; use a Linear identifier such as `ENG-42` or an
  issue UUID.
- `local:<N>` or a local Markdown path.
- `github:<N>`, `#<N>`, `owner/repo#<N>`, or a GitHub issue URL.
- `linear:<TEAM>-<N>`, `linear:<issue-uuid>`, or a Linear issue URL. A bare
  Linear identifier is accepted when `workItems.source` is `linear`.
- `http:<provider-name>:<id>`, `http:<provider-name>:<URL>`, or a URL belonging to that provider's
  configured base URL.
- `repo:<slug>:<ref>` or `project:<ref>`, where `<ref>` is any form above:
  the same reference looked up only in that bound repository, or only in the
  effective project source, in either setup mode. These scoped forms are accepted by all
  work-item commands in a named project and are an error without a project (they are never
  read as a bare value or a path).

Prefixed forms (`repo:`, `project:`, `local:`, `github:`, `http:`) are read
first, so an HTTP id may contain `:`, `/` and `#`. A value with exactly one `/` before a `#`
(`owner/repo#N`) is a GitHub reference: an invalid owner, repository or number
is an error, never a local path. Errors that echo a URL omit its credentials,
query and fragment.

Malformed HTTP(S) scheme attempts are errors before local path detection.
Use `./` for a local filename beginning with an ambiguous scheme. Linear URLs
reject backslashes, literal or encoded dot segments, encoded separators and
encoded hosts before URL normalization; scheme/host case and the default HTTPS
port remain accepted.

An explicit reference selects its source regardless of the configured
default. Linear workflow template `{{work_item_number}}` uses the Linear
identifier (for example `ENG-123`) because Linear issues do not have a global
numeric work-item number. A bare value never triggers source probing: resolution uses exactly
the configured source. Unknown sources, missing items and provider errors
fail the command; they do not fall back to local files or another provider.
Named-project commands use shared multi-source lookup, described next.

### Work items for a workflow in a named project

A project has several places a reference such as `42` or `#42` could mean:
each bound repository's own work-item source and, with project-owned setup,
the effective project source. All work-item commands therefore look
the reference up in every one of them instead of only the effective source.
The normative table of forms, sources, containment and errors is in
`aspec/architecture/design.md`, "Workflows in a named project".

- A reference that names one exact item is used as given: `owner/repo#N`, an
  issue URL, a provider form, a path, or a `repo:<slug>:`/`project:` scoped
  form. `owner/repo#N` selects that issue even when the repository is a
  secondary binding.
- `42`, `#42`, `github:42` and `local:42` do not name a repository. Each
  source that has a matching item contributes a candidate. `github:` and
  `local:` fix the kind of source, not the repository.
- One candidate is used, and its origin is shown before launch
  (`Work item: [web] aspec/work-items/0042-navbar.md — Fix navbar`).
- Several candidates are shown as the first stage of the workflow
  prerequisite review, one numbered row each: source label (repository slug or
  `project`), kind, identity, title, and the reference that selects it. A
  person chooses one; Esc or Ctrl-C aborts the run with nothing created. The
  same issue found through several repositories is one row naming all of them.
- Without a person to ask (`--headless`, `--json`, API, queue,
  `--check-prerequisites`) several candidates are an error with exit code 2
  and API code `work_item_ambiguous`. The message lists the same rows and ends
  with `pass one of the references above to choose`. Nothing has been created
  at that point: no worktree, image, setup step or agent.
- No candidate is exit code 4 (`work_item_not_found`) and names every source
  that was consulted. A source that could not be checked (network,
  authentication, rate limit, unreadable directory, invalid
  `workItems.source`) requires prerequisite selection of a verified candidate.
  Without a known candidate or interactive choice, it is exit code 1
  (`work_item_lookup_failed`); the message names the failed source and gives
  exact references when available. A failed lookup is never treated as "no match".
  A provider "not found" counts as a failed source when another source
  matched (providers answer the same way without access), and an `origin`
  that cannot be read is a failed source, not "no GitHub origin".
- Scope prefixes are case-insensitive. A bare reference must be a plain
  number (`42`, `#42`). A scoped exact reference that does not belong to the
  scoped source fails with exit code 2 (`work_item_scope_mismatch`).
- In either setup mode, the effective source's repository-less GitHub forms
  (bare numbers under `workItems.source = "github"`, `#N`, `github:N`) use the
  effective `workItems.github.repository` (`owner/repo`) when set,
  otherwise the primary repository's `origin`.
- Every work-item setting inherits defaults → global → primary → project,
  then task/environment/command overrides, independently of setup source.
  Relative directory and template paths use the primary root. Providers remain global-only.
- `project:<ref>` selects the effective source in either setup mode. `repo:<slug>:`
  paths always use the named binding's root. These scopes work in every work-item command.
- Workflow prerequisite choices are paginated. They also resolve tied HTTP URL
  providers and distinct workflow files matching a relative name, before allocation.
  Absolute workflow paths and explicit `./` paths select one file directly.
- Local directories use `aspec/work-items` by default, overridden by the primary repository's
  `workItems.dir`, then by the project's `workItems.dir`, in either setup mode. Relative paths
  use the primary root. Absolute paths inside the primary repository or project folder are
  accepted; paths outside those roots are refused. An inherited primary file is listed once.
- Rows and errors show titles and redacted identities only, never work-item
  text, URL credentials, queries or fragments.
- The chosen item is fixed for the run. Agents read it at
  `/awman/work-items/<key>.md` (read-only) in every container. Resume checks
  the saved identity and refuses a different item with the existing
  "different work item" error; the same number from another repository is a
  different item.
- `--check-prerequisites` reports the work item's origin, or the candidates,
  with the rest of the report and starts nothing.

Default-project sessions and every other command keep the single-source rules
above, including `#N` meaning the issue on `origin`.
The `--issue` spelling is removed and frontends that still receive it give a
migration hint to use `--work-item github:<N>`.

Linear reads require `LINEAR_API_KEY` in the awman process that receives and
resolves the command; creation also requires `workItems.linear.teamId`. Remote
clients do not forward their key to the receiving server. The tracker key is
not passed into the agent environment unless separately authorized. Remote
issue edits publish draft changes while the agent runs; cancellation does not
undo published changes, and conflicting edits or uncertain creates retain a
recoverable draft.

Linear final draft publishing honors an outstanding retry delay, attempts at most
three uploads within a 60-second wait budget, and rechecks conflicts before
each update. Exhaustion reports the remaining delay and retains the draft.
Uncertain creation is terminal for the session and is never retried.

An omitted creation team does not affect reads. A configured invalid team UUID
is a configuration error for every command, consistently with validation of
other configured values; it must be removed or corrected before use.

## Generated branch and worktree names

Normative rules are in `aspec/architecture/design.md`, "Repository checkout
naming" and "Workflow prerequisite lifecycle"; this is their user-visible
surface.

- **Readable by default.** Every branch and worktree folder awman generates is
  named after the work: the public identifier and title of the work item
  (`awman/ENG-123-some-issue-name`), else the workflow file's name, else a
  plain word (`work-item`, `workflow`, `session`). Names never contain a UUID,
  run ID, internal key or hash, and never the project's name. All repositories
  of a named project are suggested the same name.
- **Leaf, not path.** Worktrees stay under
  `~/.awman/worktrees/<repo-key>/<name>`. Only the final folder follows the
  naming rule; `<repo-key>` keeps its internal hash, and output may show the
  full path. A `/` in the branch is never a nested folder: `connor/ENG-123-fix`
  is checked out in `connor-ENG-123-fix`.
- **Settings.** Three ordinary settings, valid in global, project and repo
  configuration with the usual precedence, provenance, `config set`/`unset`
  and project-editor behavior; there are no dedicated flags.

  | Key | Default | Values |
  |---|---|---|
  | `worktree.naming.prefix` | `awman` | text; empty means no prefix and no prefix separator |
  | `worktree.naming.prefixSeparator` | `/` | `/`, `.`, `-`, `_` |
  | `worktree.naming.partSeparator` | `-` | `-`, `_`, `.` |

  | Prefix | Prefix separator | Part separator | Name |
  |---|---|---|---|
  | `connor` | `.` | `-` | `connor.ENG-123-some-issue-name` |
  | `connor` | `/` | `_` | `connor/ENG-123_some_issue_name` |

  Enter the prefix and its separator separately (`connor` and `/`, not
  `connor/`). A prefix ending in a separator, or any other invalid value, fails
  before anything is created with a message naming the key and the layer that
  supplied it; awman never repairs the value or falls back to `awman`. Unsetting
  a key inherits the next layer; an empty prefix is a value.
- **Review before anything happens.** When an interactive workflow will create
  branches or worktrees, the initial prerequisite review always appears, also
  with no unmet prerequisite, and lists the branch and worktree name for every
  repository. Its actions are Enter (satisfy the prerequisites, or start, with
  the names as shown), `n to edit branch/worktree names`, and cancel. Nothing
  is written, built, committed or created until the review is accepted.
- **One editor.** `n` opens a single scrollable list of every repository with
  its branch field, worktree field and read-only destination. Up/Down move
  between fields, Enter edits the selected field with its text prefilled, Enter
  again commits it, Esc cancels that edit, and Done/Back (or Esc) returns to
  the review, which shows the changed names. Reopening keeps the edits and the
  position. Editing a branch updates that repository's suggested worktree name
  until the worktree name is edited itself. Typed values are used exactly as
  entered or refused with a message for that field and repository; they are not
  slugified or prefixed. The TUI, the local CLI and the relayed CLI provide the
  same editor; none asks one question per name.
- **Labels.** A branch given with `--branch` and a pull request's own head
  branch are shown as given and are not editable; a reused worktree is labelled
  as existing. A workflow's `checkout_create_branch` value is likewise used as
  written.
- **Collisions.** A name already used by another branch, worktree or folder is
  shown as a warning naming what it conflicts with, and the field already holds
  a free alternative with a numeric suffix (`…-2`, `…-3`). A conflict that
  appears later returns to the same review with the draft kept. awman never
  reuses, resets or overwrites the other branch or folder.
- **Unattended runs.** `--headless`, `--json`, the API, queue, squad and worker
  routes never show the review. They take the name, or the next free numeric
  suffix, and report the branch and path they used. `--check-prerequisites`
  lists the planned names and changes nothing.
- **Resume.** A run resumes the branch and worktree it was given, whatever the
  work item's title, the project's name or the naming settings are now.
- **Earlier versions.** Branches and worktrees created under earlier naming
  are left as they are and are not found, migrated or resumed automatically.
  Open them with the session selectors below (`--branch <branch>` or
  `--worktree <name-or-path>`).

## Session worktree selectors

The two single-agent session commands (interactive chat and the one-shot
prompt) accept three mutually exclusive, valued selectors that run the session
in a linked Git worktree of the invoking repository instead of the invoking
checkout:

- The branch selector picks a worktree for a branch. Remote-only: fetch it and
  track the remote branch (adding a fetch mapping for it when the remote's
  refspecs do not cover it). Remote and local: fast-forward the local branch
  when possible, never discarding local commits. Local-only: use it. Neither:
  create it from the invoking checkout's `HEAD`, reporting that uncommitted
  changes are not carried over. A missing `origin` is warned about and treated
  as no remote; network or authentication failures are errors, never a
  fallback to creation.
- The pull-request selector (a number, a github.com pull-request URL, or
  `owner/repo#N`) picks a worktree for a GitHub pull request. A
  same-repository PR uses its head branch like the branch selector; a fork or
  deleted-head PR uses a generated local branch from `refs/pull/<N>/head`
  (`awman/pr-<N>-<title>` with the default naming settings) and warns that
  pushes to `origin` will not update the PR.
- The existing-worktree selector (a name or a path) reuses an existing linked
  worktree of this repository. It never fetches, checks out, merges or creates.
  A name is the exact folder name under the repository's worktree directory;
  no alternative or historical spelling is tried. Together with the branch
  selector it is the way to open work created under earlier naming.

The selectors are catalogued for the CLI and TUI only; every other frontend
refuses them with the standard "not available" error. The workflow command's
boolean worktree switch is unrelated and keeps its workflow-managed lifecycle.

Flags precede the prompt. The shared catalogue parser rejects standalone known
options in a greedy prompt tail, including global/inherited options, short
aliases and recognized clusters, and `--name=value` forms. It never scans inside
a prose argument. A `--` before the first prompt token marks the entire tail
literal; a later `--` is prompt text and does not disable the guard. This intent
survives CLI/TUI/API forwarding. Errors use usage exit 2 / API `invalid_request`
and explain moving options before the prompt or using a pre-prompt `--`.
Correctly positioned `--agent-flag` consumes one value even if it begins with `-`.

`exec prompt` requires a nonblank task or resolved work-item content in every
interaction mode, before image preparation or launch. Runtime wait failures are
command failures (`runtime_wait_failed`, nonzero exit), and known provider
nonzero exit codes are preserved, including when cancellation races completion.

Host Git that contacts a remote for these selectors refuses repository-scoped
(local or worktree) configuration that selects a transport program, proxy,
credential helper or TLS material; never lets SSH prompt (batch mode, unless
the user chose an SSH command in their environment or global config); and is
bounded by a timeout. The pull-request lookup always names the `github.com`
host explicitly.

Created worktrees live under `~/.awman/worktrees/<repo-key>/` in a folder named by
[Generated branch and worktree names](#generated-branch-and-worktree-names): the
branch's readable form for the branch selector, and the pull request's number and
title for the pull-request selector, with a numeric suffix when that folder name is
taken. A branch already checked out in a worktree is found through Git's worktree
registration, not through the folder name. When an interactive session will create
a worktree, a synthesized pull-request branch or auxiliary project worktrees, the
same naming review and editor are shown first; a requested branch and a
same-repository pull-request head stay as given. Reusing an existing worktree asks
nothing.
They are retained: the commands report `Worktree kept at <path> (<branch>).`
on exit and never merge, delete or prune. In a named project, a launch that fails
or is cancelled before a container starts removes the clean, unused worktrees it
created (the selected primary worktree included) and names every worktree it kept
or could not remove. Default-project sessions are unchanged.
Agent, trust, config and overlays resolve from the invoking checkout, not the
worktree.

## Git in agent containers

The selected checkout is mounted directly; there is one Git state. What an
agent stages or commits is immediately what host Git sees, and no publication
step exists. The links between the selected checkout, the main checkout and
sibling worktrees receive best-effort protection from the mount layout
(`aspec/architecture/security.md`, "Worktree Git metadata protection"). User
interfaces state the consequences in these terms and never promise more:

- `git worktree list` in a container shows the live registry, including
  worktrees added on the host later. Paths are host paths; those not mounted
  are reported by Git as prunable.
- `git worktree add`, `remove`, `move`, `prune`, `repair`, `lock` and
  `unlock` against the host repository fail in a container with a read-only
  filesystem error. Creating linked worktrees of the host repository from
  inside a container is not supported. awman does not intercept or rewrite the
  command; the error is Git's.
- Explicit `git gc` fails in a container. In a linked worktree session,
  commands that write repository configuration, delete or rename refs, or
  pack refs also fail; committing, branching, merging, rebasing, fetching and
  pushing work. Run the restricted commands on the host.
- Help, documentation and messages say that shared objects and refs remain
  writable (history is not isolated), that agents sharing a writable checkout
  can interfere with each other, and that `docker()` is outside the
  protection.
- **Refusals** happen before any agent starts and name the cause and the way
  out:
  - a runtime that cannot build the protected view:
    `` runtime `<runtime>` cannot protect Git worktree metadata for <path>; select a read-only workspace or a non-Git directory ``;
  - an unsupported Git layout: `unsupported Git layout for <path>: <reason>`;
  - an overlay that exposes protected metadata under another path:
    `overlay <host path> exposes protected Git metadata of <repository>`;
  - a container or saved run created before the current protection:
    `<container or run> was created without the current Git metadata protection; stop and recreate it (the checkout at <path> is kept)`.
- No command reports, checks or repairs worktree health, and no flag turns
  the protection off.

### Host Docker access: `docker()`

- The interface is the overlay `docker()`: `--overlay 'docker()'` or
  `-o 'docker()'` (quote it; parentheses are shell syntax). It takes no
  arguments: `docker(/path)` and any other argument are refused with
  `invalid overlay spec 'docker(…)': docker() takes no arguments`.
- It is accepted wherever `--overlay` is, and in the `overlays` setting.
  It grants access only from the invocation (`--overlay`, `--set overlays=…`,
  `AWMAN_OVERLAYS`) or the user's global configuration. In repository or
  project configuration, a workflow file, a generated workflow or a squad
  task it is a request only: without a grant the run continues without host
  Docker access and warns
  `` docker() in <source> does not grant host Docker access; pass --overlay 'docker()' or set it in ~/.awman/config.json ``.
  A granted invocation applies to every agent of that command, as the retired
  flag did.
- It is refused with a read-only workspace
  (`docker() gives the agent the host Docker daemon, which can write to the workspace`)
  and on a runtime without the Docker socket bridge, whichever source
  declared the grant. Because the grant can come from configuration, this is
  validated on the effective grant rather than declared as a flag conflict.
- Before each agent execution that has the grant, awman prints one warning
  (CLI: stderr with the usual `awman warning:` prefix; TUI: status log; API:
  a warning status event; workflow steps: prefixed with the step):
  `docker() gives the agent access to the host Docker daemon. It can start containers with additional host mounts and modify files outside this workspace, including other worktrees' Git metadata. Worktree mount protection does not cover this access.`
  It is never written to stdout, is not suppressed by `--json` or
  non-interactive mode, and appears once per execution however many sources
  declared the overlay.
- **`--allow-docker` is removed**, like `--mount-ssh` before it. It is
  recognized before parsing, on every command and frontend that had it, and
  answered with
  `` --allow-docker has been removed. Pass `--overlay 'docker()'` instead (or add "docker()" to `overlays` in ~/.awman/config.json). See `docs/08-overlays.md`. ``
  It is a usage error; nothing is launched and no grant is inferred. API and
  remote requests carrying the flag receive the same message.

## Credential prerequisite decisions

Credential grants require explicit decisions and are never implied by bulk
approval or automatic progression. Interactive frontends share the same command
prompts and safe dismissal defaults; unattended frontends use policy and explicit
inputs. Remote clients cannot widen the operator's credential ceiling without a
global opt-in. Check-only output exits 0 only when every check is satisfied,
otherwise 1 (including unknown checks). Summary Enter continues to the questions,
`n` opens the branch/worktree name editor when the run will create checkouts,
and Esc or Ctrl-C cancels. Prerequisite answers use ordered numeric keys, then
letters for longer lists. Invalid credential inputs, refused widening and unresolved fail policies
use exit 2; explicit abort uses 130. Per-command syntax belongs in the generated
command reference.

## Exit codes

Exit codes are classes of outcome, not per-command codes:

| Exit code | Class |
|---|---|
| 0 | Success. |
| 1 | Runtime failure inside a lower layer (engine, data, transport). |
| 2 | Invalid usage: bad flag value, missing required input, a conflict, or required interactive input unavailable in a non-interactive context. |
| 3 | The Docker or Apple Containers backend is missing or failing (`ContainerRuntimeUnavailable`, `Container`). Builtin runtime and image-builder failures are class 1. |
| 4 | A referenced resource (file, work item, template) does not exist. |
| 130 | Aborted by the user (Esc in the TUI, Ctrl-C on the CLI). |

A command that introduces a new failure mode maps it to the class it
belongs to rather than inventing a new code. Every error type's exit-code
mapping is an exhaustive match, so a new variant must pick its class.
A workflow the user must fix before anything runs (a step that resolves to no
agent, two concurrent steps sharing a settings profile) is class 2. A host
settings copy over its budget with no decision available
(`host_settings_budget_exceeded`) is class 2; cancelling its recovery is 130.
The `aw` built-in's setup and manifest refusals (`aw_setup_missing`,
`aw_manifest_*`) are class 2, except a reviewer's decline, which is class 1 like
other declined approvals; see "The aw built-in".

The CLI prints an error as `awman: ` followed by the error's own text, which
names every fix as an `awman` command, and then any CLI-only next step it keys
by the error's stable code (for an unknown command, where `awman --help` is).
A command relayed to the daemon prints the same: the CLI applies the same
code-keyed table to the relayed code and message.

## Cleanup (`clean`)

`awman clean [--dry-run] [--yes] [--squad-env]` is the one cleanup command.
There is no second cleanup command and no blanket prune. The safety rules are
in `aspec/architecture/security.md` ("Cleanup safety") and the plan model in
`aspec/architecture/design.md` ("Cleanup plan and inventories").

- **Scope.** Clean inspects the data home, the configured builtin state
  directory and every supported runtime family that is installed and reachable
  on this host (Docker, Apple Containers and builtin), whatever `runtime.kind`
  selects. It uses the already configured local endpoints and state roots; it
  never starts a daemon or service, changes the selected runtime, enumerates
  other Docker contexts or scans a parent directory. Docker Sandboxes (`sbx`) is
  a retired runtime: it is never inspected, and nothing in it is listed or
  removed.
- **One plan.** Discovery is read-only and produces one typed plan. Every
  entry names its category, its runtime or store, a size or the explicit word
  `unknown`, and its disposition: *eligible*, *retained* with a concrete
  reason, or *unavailable* (skipped) with a reason. `--dry-run`, the
  confirmation and a `--yes` run all show this same plan; a frontend renders it
  and derives no entry, reason, size or total of its own.
- **Sizes.** A size is exact, estimated or unknown and is never invented.
  Storage shared by several entries (layers, cache) is counted once in a
  total. A logical image size is shown apart from the estimated reclaimable
  bytes, and the two are never added together. A total that includes an
  unknown size says so.
- **`--dry-run`** prints the plan and exits 0. It deletes nothing, builds or
  imports no image, starts no service and changes no registry or catalogue.
- **Confirmation.** Without `--yes`, an interactive frontend asks one keyed
  question for the whole plan (see "Prompt and dialog conventions");
  declining deletes nothing and exits 0. Without `--yes` and without
  interactive input the command refuses with class 2. A plan with nothing
  eligible asks nothing; it still shows what was retained or skipped.
- **`--yes`** answers that question only. It does not hide the plan and does
  not skip any safety check or revalidation.
- **`--squad-env`** is opt-in. Only with it does the plan include the saved
  squad daemon environment in the OS keychain, in the same preview and
  confirmation as everything else; `--dry-run --squad-env` previews it.
  Plain `clean` and `clean --yes` never touch the keychain. The entry names
  the keychain item and never prints a value, and states that a running squad
  keeps its in-memory environment while a restart loses the stored copy.
- **Results.** After deletion every plan entry has one result — *deleted*,
  *already absent*, *retained*, *skipped* or *failed*, with a reason for all
  but the first — followed by totals of deleted, retained, skipped and failed
  entries. An entry that became active or changed after the preview is
  retained with that reason; one that was removed meanwhile is "already
  absent" and is not counted as deleted. One failure does not stop the
  remaining entries.
- **Exit codes.** 0 for a completed run, nothing eligible, a declined
  confirmation or a dry run — retained, skipped and already-absent entries do
  not change it, and neither does a missing or unreachable runtime, which is
  a skipped entry rather than a class 3 failure. 1 when at least one deletion
  that was attempted failed. 2 when confirmation was required and no
  interactive input was available. Cancellation is 130.
- **Parity.** The flags, the plan, the question and the results are the same
  on the CLI, the TUI and every frontend attached to an instance, which asks
  the question as a scrolling review. `clean` is refused as a daemon API
  command and is not relayed: it deletes on the host it runs on, after that
  user's answer. The plan and results
  travel as additive fields of the existing command outcome; a peer that does
  not know them still receives the counts it already understands.

## Prompt and dialog conventions

- Every interactive choice shown to the user — a CLI stdin prompt or a TUI
  modal alike — is described by one `Prompt<D>`-shaped value that Layer 2
  owns: a title, an optional body, an ordered list of typed choices (each
  with a key, a label, and a value), and an explicit default returned when
  the user dismisses the prompt without choosing (or no default, which
  makes dismissal an abort). A frontend renders that shape — mapping a
  keystroke or a button to a choice's value — and holds no label, hotkey,
  or default of its own.
- A confirmation for a destructive or irreversible action always has a
  flag that skips it for scripting, and refuses instead of guessing when
  neither a TTY nor that flag is available.
- Dismissing a prompt (Esc, or a "No"/"Cancel" choice) never partially
  applies the action it was confirming.
- In the TUI, Ctrl-W opens workflow controls throughout an active workflow,
  including final review after all agent containers have exited. Esc at final
  review only dismisses the board; it does not pause or end the command.
  Ctrl-W reopens it until the user chooses Finish, Pause, or Abort. Builtin
  and daemon backends share this behavior.
- The Workflow Control Board and the step-complete question are answered
  with a typed workflow choice (`launch_next`, `continue_current`,
  `restart_current`, `cancel_to_previous`, `finish_workflow`,
  `retry_failed_step`, `pause`, `abort`, and `open_control_board` from the
  step-complete question), never a frontend's character. Layer 2 owns which
  choices a board shows, their labels, which are available and why the
  others are not, the board's title and what Esc is called, and the key a
  keyed frontend types for each (`>`, `v`, `^`, `<`, `f`, `r`, `p`, `a`,
  `W`). The request carries that whole table (`choices`: choice, label,
  availability, reason), so every frontend renders the same words and
  derives no availability of its own; the engine refuses a choice the board
  did not offer. Esc dismisses a running step's board and pauses otherwise.
  The TUI keeps its arrows, Enter and Ctrl-C for the same choices; the CLI
  prints the keys and labels.
- The mount-scope question is raised as a typed dialog carrying its Layer 2
  `Prompt<D>` and is answered with the prompt's own decision
  (`mount_git_root` / `mount_current_dir_only` / `abort`), never a
  character; its keys come from the prompt in every frontend. Esc answers the
  prompt's dismissal default (abort). A
  headless CLI answers from its profile without asking.
- Every other keyed question (worktree, merge-back, resume, capacity, init
  and ready questions, queue checkout) is a Layer 2 `Prompt<D>` sent as a
  `custom` dialog (or a scrolling `review`), and decoded through the same
  prompt, so a key means the same answer in the TUI, a relayed CLI and a local
  CLI. Layer 2 always names Esc: `dismiss_label` is the label of
  the prompt's dismissal answer, or `prompts::ABORT_LABEL` ("Cancel") when
  dismissing aborts; every frontend shows that label and none has a
  fallback of its own. A `'
'` choice is answered with Enter in every
  frontend (a gated one only once the review's body has been read); a
  single-key `custom` question also takes Enter as its one choice, and any
  other multi-key question requires its key. The CLI reads a typed key or
  its number; an empty answer is the `'
'` choice when the prompt has
  one, otherwise the dismissal when it answers one of the choices, and
  anything else (including an empty answer to a question whose dismissal
  aborts) is asked again. Ctrl-C aborts the command (exit 130) and is never
  an answer — in the TUI too, where Ctrl-C at any command dialog interrupts
  the command and Esc is the dismissal. A commit message dismissed with Esc
  commits nothing. A text question prints its title once, its body, the
  default an empty line takes, and the CLI's own dismissal key; Layer 2 text
  names no key.
- Init's Dockerfile question, `new spec`'s kind, the CLI squad interview's
  workspace, mount-scope and yes/no steps, `squad remove`'s directory
  question, `clean`'s confirmation and `ready`'s
  image-source questions are all such keyed prompts. Dismissing init's
  Dockerfile question (or the path after "use an existing one") skips the
  step and writes no file; a headless run still answers `CreateNew`.
  Dismissing any image-source question leaves the source unconfigured and
  writes nothing.
- The host-settings recovery questions ("Host settings copy budgets and
  recovery") are keyed prompts, text questions and one row list, all from
  Layer 2. Dismissing the overview cancels the launch; dismissing any later
  question returns to the overview without applying or writing anything.
- A relayed list of data rows (`ListPicker`, the queue's work-item picker)
  is numbered with no default: an empty line or Esc dismisses and a typo is
  asked again.
  Workflow-control routing belongs to the command lifetime: replacing a
  container must neither invalidate its sender nor discard queued Ctrl-W
  requests. Container-specific status feeds remain scoped to their launch.

## Hint and help-text style

- A command or flag's help text is one sentence: capitalized start,
  trailing period, describing the effect, not the implementation.
- A side effect that isn't obvious from the flag's name — an implied flag,
  a value it forces, a frontend it's hidden from — is stated inline in
  that same sentence, not left for the reader to infer from behavior.
- Long-form help (a second paragraph of context, only where the one-line
  summary isn't enough) is separate catalogue data from the summary, never
  a concatenation the frontend builds itself.

## Command-surface hygiene

- An unrecognized command path is corrected against its actual siblings
  (not a hardcoded top-level list) within a small edit-distance threshold,
  and reported as unknown — never silently guessed — outside that
  threshold. The catalogue owns this lookup so every frontend suggests the
  same correction from the same source.
- A retired flag is recognized before parsing and answered with a
  migration hint, not clap's generic unrecognized-argument error.

## Frontend visibility and parity

- Three frontend kinds exist: CLI, TUI, and API. A command or flag's
  visibility across them is catalogue data, not a frontend-side branch —
  see the visibility field on each catalogue entry and its projection into
  `docs/14-command-reference.md`.
- Each command's API availability is a catalogue value (`ApiAvailability`), never
  a frontend-side branch: `Disabled`, `Standard`, `LocalOwner` (authenticated
  owner on the local listener only) and `LocalAutomationTerminal`. Long-term
  policy still excludes request-owned PTYs: an HTTP request cannot safely own a
  PTY's terminal lifecycle for the duration of the command, so an interactive
  or PTY-bound command stays `Disabled` for the API.
- **Narrow exception — `chat --automation`.** `chat` is `LocalAutomationTerminal`.
  It is reachable through the daemon command API only for the authenticated
  owner on the local listener, only with `--automation`, `--settings-profile`
  and effective interactive mode (admission fails `invalid_request` otherwise,
  `forbidden` for any other principal or listener, including forwarded, network,
  and relay origins; the owner/listener check is re-run when a queued
  command starts). The PTY is owned by the daemon's execution, not by the HTTP
  request: it outlives viewers and is driven through the single terminal
  protocol with ownership, revision and idempotency fences. All other
  interactive and PTY-bound commands (`attach` and its `squad attach` alias, `chat` without
  `--automation`, and so on) remain excluded. `agents profile list|delete|close`
  are `LocalOwner`; `exec prompt` and `exec workflow` remain `Standard` but their
  `--settings-profile`, `--agent-session` and `--automation` flags are owner-local
  and excluded from `remote exec`.
- Where the same decision is available from more than one frontend, its
  label, default, and behavior are identical — verified by parity tests
  that assert against the catalogue and the shared prompt/dialog data, not
  against a second copy of the literals.

## HTTP API

- Every newly generated error body is `{"error": "<message>", "code": "<snake_case>"}`. The
  `code` is stable and documented once, in the error-code table in
  `docs/09-api-and-remote-mode.md`; existing `error` text is preserved for compatibility. Codes
  are defined by the `ApiError` type in `src/frontend/api/`, and the
  asynchronous `result.failure.code` reuses the same vocabulary where the
  conditions overlap. Idempotent replays preserve stored bytes; errors cached
  before error codes were introduced may lack a code until the 24-hour expiry.
- Every new user-visible route, request field or event type adds an entry to
  the `features` list reported by `GET /v1/status` in the same change. The
  list must not contain duplicates; a test asserts this.
- A route is never removed within `v1`. When a resource gets a better path,
  the old path keeps being served and the docs point to the new one. The one
  exception is a route that only ever served a prerelease feature that has
  itself been removed (the web app routes, WI 0156).
- The API server binds `127.0.0.1` only, with no option to listen elsewhere;
  a client on another machine reaches it through an SSH tunnel or a reverse
  proxy on the server host. A configurable bind address — with TLS required
  for any non-loopback address — is specified by WI 0140 and is not part of
  the current surface. A remote client whose connection to a non-loopback
  address is refused says this in its error instead of reporting only the
  transport failure.

## Remote execution

- A client command that runs another command on an awman server
  forwards every flag it declares, apart from its own
  transport flags, as the argv the server's API parser reads. A flag the
  server cannot honour for a remote caller is left out of the client
  command's catalogue entry, so it is refused as an unknown flag; it is never
  accepted and dropped.
- A client that follows a remote command to completion exits with that
  command's result (non-zero when it failed, was cancelled, or following
  stopped before it finished). A client that only submits exits 0 once the
  server accepted the command.

## Output and configuration

- Across Docker, Apple Containers and builtin, preparation
  reports work rather than every internal check. Image preparation is quiet
  when an installed image can be reused, including
  when no source is configured. When acquisition is needed, use one progress
  row, `Preparing <tag> (<source kind>)`, through completion or failure. This
  includes acquisition-cache checks and does not claim a transfer or extraction.
  Routine progress omits source references, full digests and duplicate completion
  summaries; warnings and actionable failures remain visible.
- Building runtimes report builds only when needed; reuse must never report a
  completed build. Phase labels describe checks until work is known to be
  needed. The CLI omits phase transitions and relies on work progress and the
  final readiness summary. Raw build output is shown without a `running` suffix
  on every line; there is no additional debug-style completion dump.
- General networking guidance belongs in the runtime guide, not in every preparation log.
- Human-readable output goes to stdout, diagnostics to stderr. A
  machine-readable output mode replaces the human renderer entirely rather
  than appending structured data alongside it.
- The TUI takes over the terminal via Ratatui; a container's own PTY
  output is forwarded through it, ANSI escapes and all.
- Ordinary configuration resolves in one order, highest precedence first: an
  explicit flag, then an environment override, then task config where a
  task exists, then repo-scoped config, then project config, then global
  config, then the catalogue's built-in default. A command never reads
  configuration through a path that skips a level of this order. The
  project level exists only for a session in a named project; a Default
  session resolves exactly as before. In a project that uses
  project-owned setup the repo level is omitted, because the project
  folder's `config.json` replaces the primary repository's ordinary
  settings (see `aspec/architecture/design.md`, "Projects").
- Configuration output names the layer every value came from, including
  `project`, and states the project's single setup source (`primaryRepo`
  or `project`). A scope selector for editing project settings names the
  project; project metadata (`project.*`) is never settable as a
  configuration key.

Agent status reporting is controlled by `agents.programStatus.enabled`
(default `true`). TUI host-terminal status emission is controlled separately
by `tui.programStatus.emit` (default `true`); it can be disabled for one run
with `awman --set tui.programStatus.emit=false`. Daemon-managed interactive
terminals start at `daemon.terminal.cols` × `daemon.terminal.rows` (120 × 40
by default), and retain their size after launch. Pushed-worker runs select
`interactive` or `headless` mode through `daemon.features.worker.push.interaction`;
its `allowOverride` controls whether a run can request a different mode (default
`true`). Configuration accepts the pull-worker interaction setting, but no pull
worker runs currently.

Squad runs are always interactive: every Squad run has PTY terminals of
`daemon.terminal.cols` × `daemon.terminal.rows` and a tab (see "Squad in the
TUI"). No setting, flag, task field or override makes one headless.
`daemon.features.squad.interaction` and `daemon.features.squad.allowOverride`
(and `AWMAN_DAEMON_FEATURES_SQUAD_INTERACTION` /
`AWMAN_DAEMON_FEATURES_SQUAD_ALLOW_OVERRIDE`) are retired settings, handled by
the one retired-settings mechanism (`src/data/config/retired.rs`):

- a value in a config file is dropped on load with a warning that names the key
  and says Squad runs are always interactive; it never stops awman or the daemon
  from starting, including on a live daemon config reload;
- the next write of the global file omits it;
- a `--set` or environment value is ignored with the same warning;
- `config set` refuses both keys with a designed error that says Squad runs are
  always interactive, and neither key is listed, completed or shown by `config`.

A stored `headless` therefore stops applying and the warning says why. The
worker push and pull interaction settings are unchanged.

`daemon.features.worker.snapshotMethod` says how new workspace snapshots are
stored: `git-refs`, the default and only value. It is global only, so a
repository can't choose where its files go. `GET /v1/status` names the method
in use and the ones this awman can read under `snapshots`.
Snapshots are for the owner-only local listener; a network key gets `403`.
The `workspace_snapshots` capability says that a remote session can take them
and start from one.

### Workspace exclusions

Use `workspace.excludedDirs` and `workspace.excludedFiles` in global,
repository or project configuration. Both are optional string lists with
default `[]`. They control the mounted workspace independently of
`agents.hostSettings.overrides.<agent>.exclude`, Git ignore rules and the
image build context.

```json
{
  "workspace": {
    "excludedDirs": ["app/node_modules"],
    "excludedFiles": ["app/local.override.json"]
  }
}
```

- Use literal paths relative to the root of each actual mount, even for a
  subdirectory checkout or worktree. With this example the directory is
  `/workspace/app/node_modules` in a normal session or
  `/workspace/repos/web/app/node_modules` in the `web` repository of a named
  project. Changing the guest working directory has no effect. Spaces within
  names are valid. Reject absolute paths, traversal, empty or dot components,
  ambiguous separators, patterns and protected Git paths. Errors name the
  key, entry, scope and affected binding.
- Add matching global entries first, separately on each launch for each
  selected mount. Silently ignore global paths missing there or outside the
  selection. They cause no placeholder, mount, notice or runtime requirement.
  Next add that repository's own rules, including every secondary's in
  either setup mode, then add project rules to each repository. These rules
  also apply to missing targets. A workflow's `repos` only selects which
  mounts participate in that step.
- `AWMAN_WORKSPACE_EXCLUDED_DIRS` and `AWMAN_WORKSPACE_EXCLUDED_FILES`,
  then `--set`, add entries using the usual comma-separated list syntax.
  These additions also apply to missing targets. An empty item (`a,,b`)
  is an error rather than being dropped.
  Deduplicate within and across sources per mount in first-seen order.
  Conflicting file and directory kinds are errors. A directory covers its
  descendants. `config show` and `config get` list each configuration
  file's entries and the combined list, which includes environment and
  `--set` additions. `config set` edits the chosen layer's list. An empty list, reset
  or `config unset` clears only that layer. Remove a rule at each source
  that supplies it.

A directory overlay conflicts when its host source exposes an excluded
path or its guest destination overlaps the excluded target. Each distinct
conflict produces one `MessageLevel::Warning` through the launch's
`UserMessageSink` in CLI, TUI and API. Name the path, contributing sources
and decision.

| Overlay source | Result for this launch |
| --- | --- |
| Explicit `-o` or `--overlay`, or equivalent direct TUI/API request, even if also configured | Honor the requested mapping and warn that it overrides only the conflicting part of the exclusion for this launch. |
| Configuration, in the same file or any other layer in either order | Keep the exclusion, skip the conflicting overlay and warn which mapping was skipped. |

For a checkout at `/foo` excluding `bar`, `-o 'dir(/foo/bar:/foo/bar)'`
overrides the exclusion for that mapping. Only the overlap is overridden:
a mapping onto the excluded path's own guest location (`/workspace/bar`
in a normal session) replaces that target for the launch, while a mapping
that exposes the host path elsewhere is added and the target stays
excluded at its usual location. The next launch without the flag
honors the saved rule. Other exclusions, read-only restrictions and all
independent mount checks still apply. Neither decision changes configuration.

On a writable mount, the directory starts empty and the file starts absent.
The agent can run `cd app && npm ci && npm test` and create the file privately.
Processes in that container share these writes until it exits. Every new
container starts fresh, including retries and later steps of one workflow.
Run installation and tests in the same container. Other edits, including
lockfile changes, remain shared. Read-only access also prevents writes to
excluded paths. awman never renames, moves, deletes or creates host content
to enforce a rule. If the selected runtime cannot deliver the resulting
view, refuse before execution with the runtime, path and reason. Never
switch runtimes or expose an excluded host path as a fallback.

## Projects

Project diagnostics state the cause and a concrete recovery step wherever one is known.
Validation points to the affected field or repository; permission errors direct callers to
an authorized owner without revealing hidden paths. Refusals distinguish active use from
unverified crash recovery. A kept draft or a created project remains clearly identified when
later preparation fails. The TUI must make complete errors and recovery steps readable,
including in narrow terminals; stable error codes remain unchanged.

**Revised after adversarial review.** Named-project `--plan` makes all repository, auxiliary Git,
project setup and project/repo context mounts read-only; Default keeps its existing native-plan
behavior. Worktree selectors in named projects isolate all writable Git bindings, with the requested
branch/PR applying to the primary. Writable plain directories cannot participate in an isolated run.
Metadata/settings changes while a live writable setup mount exists report `project_in_use` without
discarding input; agent edits remain live and apply to future validated invocations. Deletion is also
refused while sessions, admitted jobs or runs hold project lifecycle leases.

`ready --refresh` uses the tab’s interactive terminal on both local and daemon
backends, including input, resize, cancellation and launch/exit metadata, through
the same stdio session lifecycle as `exec prompt`. Init
and ready resolve audit credentials through the normal agent auth path. The
effective `runtime.dockerfile` identifies the same target for setup, prompting
and rebuilding. Setup settings are saved and the authorized session refreshed
before freezing the launch plan and acquiring the writable setup lease. A
project-owned audit mounts every repository read-only and the project setup
writable. A primary-repository project audit mounts the primary writable and
other repositories read-only; a Default audit sees only its repository. Failed
launches, agents and rebuilds are distinct, visible failures, never successful
skips. Docker and Apple build directly; builtin uses its source/builder policy
and reports unavailable rebuilding explicitly.

Setup audits (`init`, `ready --refresh`, and `project setup --audit`) select
the agent definition's auto/edit mode when it declares one. The mode is a default,
so an agent without one (`aw`, Cursor, OpenCode 2.x) is audited too, with the "not
applied" warning. For Codex this is
`workspace-write`, so additional project directories are accepted and the
target Dockerfile can be edited. Agents without auto support retain their
normal approval behavior; audits never substitute yolo. Every launched project
audit receives all bound repositories and their paths in its prompt. Missing
directory or prompt delivery capabilities refuse the launch before building,
rather than silently limiting the audit to the primary repository. Runtime
mount permissions still enforce the audit's repository and setup access.

On the CLI, refresh owns the terminal interactively until the agent exits;
explicit `--headless` or unavailable stdin selects headless agent arguments
and piped I/O together, including `project setup --audit`. Final agent output
is drained before restoring terminal mode and reporting rebuild progress.
Where `ready --refresh --json` is supported, audit output goes to stderr;
stdout contains only the final JSON result, on local and relayed CLI routes.
Cancellation during a ready audit reaches the running execution, not only
the image preparer.

Creation commits before the optional refresh audit. Cancelling/failing the audit retains the created
project and reports preparation status; cancelling the uncommitted wizard leaves no partial project.
Independent instances launched from the same directory keep separate selections. Reconnect restores
the same instance owner. Old clients either receive a coherent Default-only projection or an explicit
unsupported-attachment error; named sessions are never relabeled Default.

- **Default stays simple.** With no named project the TUI strip shows only
  the Default square and the Squad entry (see "Squad in the TUI"); the
  new-tab flow and one-shot commands behave as before. A command runs in a named
  project only when the user selected one (a project tab, or the shared
  project selector flag); it is never inferred from another frontend's
  selection.
- **One wizard, two presentations.** The TUI presents each step in a centered,
  padded awman dialog with a progress label, a bordered text field or clearly
  marked choices, and a review page that groups paths, bindings and setup checks.
  Creating a project collects a name,
  one or more authorized repositories or directories with unique slugs, a
  default primary, and exactly one setup choice — use the primary
  repository, or create/use project-owned setup. The slug field starts with a
  suggestion from the selected repository path and shows that path. Adding a
  repository starts its path field at the primary repository's parent folder.
  Vertical options use Up/Down, and selected options show a checkmark.
  Project-owned setup also
  offers an optional default agent for its `config.json`. It shows what the chosen
  source is missing, previews the roots, mount scope, setup origin and
  creation path, validates everything before saving, and leaves nothing
  behind on cancel or failure. Validation includes every bound repository's
  config, whose narrowing policies apply in both setup modes; an invalid file
  is shown on the review page before the project can be saved.
  Errors keep the user's input. Success
  selects the project; the TUI opens its first tab if none exists. With
  project-owned setup the success dialog explains
  that `ready --refresh` in its tab runs the combined-repository Dockerfile
  agent. The same operations are
  available noninteractively, where the refresh agent runs only on an
  explicit request.
- **TUI controls.** A strip of project squares (Default, the named
  projects, and the Squad entry pinned at the bottom) is always shown on the
  left, beginning at the top of the execution window below the tab bar. The
  space beside the tab bar centers the `awman` wordmark.
  Ctrl-P enters strip selection,
  expanding it to show full project names and highlighting the active project.
  While only Default exists and Default is active, selection opens with the
  highlight on `+ new project`, so Ctrl-P then Enter opens the new-project
  wizard.
  Project rows sit directly together. The active square is cyan, the selection
  is yellow, and neither uses a dot or a filled background. The `awman`
  wordmark is muted grey. The expanded strip uses lowercase `default` and
  `+ new project` labels; collapsed squares show a single uppercase initial,
  even when projects share it, so labels have equal padding on both sides.
  Full names in the expanded strip distinguish projects with the same initial.
  The expanded `+ new project` row matches the
  project rows in width.
  Up/Down move the highlight
  through Default, the projects, a boxed `+` that is shown only during
  selection, and the Squad entry below it; they never switch projects. If the next input after opening
  selection is another Ctrl-P, it advances to the next project and starts
  cycling mode. Further Ctrl-P presses wrap through Default and the named
  projects, skipping `+ new project` and the Squad entry. More than one second after the last
  Ctrl-P, the highlighted project is confirmed as with Enter. Opening selection
  alone never starts a timer. Any other key or mouse/paste input cancels cycling
  for that selection session; arrow navigation retains its existing behavior,
  with Enter or Ctrl-P confirming the highlighted project. Enter also confirms
  immediately while cycling. Enter on `+` opens the wizard; Esc leaves without
  switching. Confirming or cancelling collapses the strip back to centered
  abbreviation squares. Ctrl-P is handled before terminal forwarding, and an open
  dialog keeps its own keys. Shift-Up/Down are not project navigation;
  Shift-Left/Right keep scrolling the workflow overview. Previous/next
  tab stay inside the selected project, and switching projects restores
  that project's last tab. The `+` and the Squad entry stay reachable when
  the strip overflows, and a terminal too narrow for the strip gets a picker
  with the same entries (Squad last).
- **Background work is never interrupted.** Tabs of other projects keep
  running and reporting; a project's square shows pending attention and
  leads back to it without switching automatically. An empty project is
  kept; in the TUI, selecting it again shows its empty state and never opens
  a tab by itself (Enter or Ctrl-T opens one). An
  unavailable empty project can be closed from the TUI without deleting its files.
- **Broken projects are shown, not hidden.** A malformed, unsupported,
  unapproved or missing project is listed as unavailable with its reason,
  its sessions cannot start new launches until it is repaired, and it is
  never treated as Default.
- **Managing projects (WI 0118).** `project create|list|show|edit|approve|delete` are owner-local
  commands over the same typed operations the TUI uses. They are not offered through
  the API or a relay. `show` prints repositories, mount scopes, primary, setup source and status,
  and for a project that needs approval the binding review (or `previous binding details
  unavailable` plus every current binding for a legacy approval). `approve` prints that review and
  commits only on explicit confirmation. `delete` names the project-owned folder it removes and
  states that repositories remain. Mutations name the revision they started from; a stale revision
  changes nothing. `project.*` metadata stays out of `config set`; `config --project` shows each
  ordinary value with its effective value and provenance and writes only the project file.
- **`--project <name|id>` (WI 0118).** `chat`, `exec prompt`, `exec workflow`, `ready` and `init`
  accept one shared selector that runs the command in that named project. It is a local-owner
  flag: API keys and relays cannot use it. The command pins and authorizes the project
  like a project tab does. An unknown, ambiguous, unapproved or unavailable selector is an error;
  nothing falls back to Default. Without the flag every command behaves as before.
- **TUI project editor (WI 0118).** While the strip is in selection mode and a **named** project
  is highlighted, Ctrl-E opens a centered overview for that highlighted project and Ctrl-D opens
  a confirm/cancel deletion dialog for it. Neither switches projects. On Default, on `+ New
  Project` and on the Squad entry both keys do nothing and leave the selection unchanged. These keys are captured in
  selection mode before tab or terminal handling; outside selection Ctrl-D keeps its next-tab
  meaning. `Ctrl-E Edit` and `Ctrl-D Delete` appear in the status strip directly above the command
  box, next to the existing selection hints, only while a named project is highlighted in
  selection mode and only for an action the Layer 2 action projection reports as available.
  The overview lists selectable sections: project details (name, repositories and mount scopes,
  primary, setup source) and ordinary project configuration (effective value and provenance). A
  section opens its own detail/edit screen; returning keeps its changes in one draft.
  Repository rows open a focused action menu for primary selection, mount scope and removal.
  Project details uses a stable-height list with primary/new badges and a separate inspector
  for the selected field or repository. Long paths never change list row heights; the inspector
  wraps the full location. The viewport stays put until focus moves outside it. PageUp/PageDown
  move by five entries; Home/End select the first/last entry. Repository actions and text inputs
  appear in the inspector without displacing the list. Narrow terminals stack the panels, with
  a compact fallback on very small screens. Contextual key hints and draft status remain visible.
  Project settings reuse the TUI config-show table and schema parser, limited to project-level
  keys, with format help, a marked draft column and explicitly labelled saved effective values.
  Both editable maps (`workflows.dynamic.agentsToModels`, `agents.flags`) show a header row even
  when every layer is empty. Ctrl+N on a map header or member asks for a name (validated against
  the shared schema; an existing name edits that member, a name from another layer creates an
  explicit project override, collisions are refused with the input kept) and then a value. Member
  values are a comma list or a JSON array of strings; `null` removes the override. Additive lists
  (`workflows.dynamic.guidance`, `overlays`, `workspace.excludedDirs`,
  `workspace.excludedFiles`) show a header plus one row per project entry. Enter/e
  edits one entry, Ctrl+N appends, u/Delete removes. An entry is one string kept verbatim, typed
  on one line with `\n` for a line break and `\\` for a backslash, and is never split on commas.
  Removing the last entry stores an explicit `[]`; u on the header removes the override. u on a
  map header removes the project's whole map; u on a member removes that member's override.
  Object-valued settings have no inline add and show the project `config.json` and JSON key.
  Applicability is projected by the command layer and only displayed: `tui.backend` and
  `tui.integrations.*` are process settings (not settable, stored values removable);
  `skills.setupDir` is ignored under project-owned setup; `runtime.dockerfile` is validated
  against the candidate setup root; `workItems.*` always override the primary repository's; a
  value overridden by a higher layer is marked shadowed, additive lists never. Rows that depend
  on a staged setup source or primary are marked pending until v. Key hints list only the actions
  allowed for the selected row; Alt+PgUp/PgDn pages the inspector. Esc cancels only the current
  input and keeps the draft. A settings resolution error is shown with recovery instead of an
  empty table. Invalid input stays in the editor for correction; global-only keys are omitted. A final
  review shows every pending metadata and config change, validation issues and affected bindings
  from the Layer 2 preview, and one Save commits the whole candidate. Esc backs out one screen;
  leaving with unsaved changes asks whether to discard or keep editing. On a stale revision or a
  validation failure the whole draft is kept, the precise errors are shown and the baseline is
  refreshed before a retry. An unavailable project's row has the same entry for repair: it shows
  the approval review, and a project that needs approval stays read-only until explicit approval
  succeeds. The dialogs use the existing centered-dialog, focus and narrow-terminal patterns and
  never interrupt background tabs.
- **Read-only observers** see project state and cannot create, edit,
  approve, delete or select projects or open tabs.

### Workflow prerequisite selection layout

Work-item disambiguation shows each verified candidate as a separate scrollable
entry with its title, source, location and exact scoped reference. Number keys
select an entry; pagination and cancellation controls stay below the scrolling
body. Source failures are shown once above the candidates. Before an isolated
project workflow creates worktrees, every bound repository receives its own Git
status decision, with the repository path shown in the prompt.

The review's names overview has one entry per repository, in binding order with
the primary first: repository label, branch, worktree folder name and, on
request or where width allows, the full destination path. It is always visible,
never folded into the satisfied checks. In the editor the selected field is
marked, long values scroll horizontally while edited and are shown in full for
the selected field, warnings and errors stay attached to their field, and the
key hints (move, edit, Done/Back, cancel) stay pinned below the scrolling list
in narrow and short terminals.

### Workflows in a named project

Normative behaviour is in `aspec/architecture/design.md`, "Workflows in a named
project"; this is its user-visible surface.

- **Fields.** Agent steps, setup entries and teardown entries accept two
  project fields, in TOML and YAML alike:
  - `repo = "<slug>"`: the entry's working directory and the repository its
    Git action targets. Absent, the primary.
  - `repos = ["<slug>", …]`: the repositories mounted for that entry. Absent,
    all bound repositories. `repo` (or the primary when `repo` is absent) must
    be in the list.
- **Errors before anything starts.** These fail with exit code 2 before the
  prerequisite review, worktrees or any container, and name the entry
  (`step '<name>'`, `setup step <i>`, `teardown step <i>`):
  - `` `repos` is only valid in a named project; this session has no bound repositories ``
  - `` `repos` must name at least one project repository; omit it to mount all ``
  - `` `repos` lists repository `<slug>` more than once ``
  - `` unknown project repository `<slug>` in `repos` (bound: <slugs>) ``
  - `` `repo = "<slug>"` is not in `repos` (<slugs>); the working-directory repository must be mounted ``
  - `` `repos` (<slugs>) omits the primary repository `<slug>`, which is the working directory when `repo` is absent; add `repo` or include it ``
  - `` push_branch for secondary repository `<slug>` needs a [teardown.publication] block; `repo` alone never publishes `` (likewise `create_pull_request`)
  - an overlay whose host directory overlaps a repository the entry does not
    mount: `` overlay <host path> exposes project repository `<slug>`, which this entry does not mount ``
- **What a narrowed entry sees.** Only the listed repositories appear under
  `/workspace/repos/`, in the project section of the prompt and under
  `/awman/context/repos/`. `read_only_workspace` and `--plan` make every
  listed repository read-only. The dynamic leader always sees all
  repositories; steps it generates may list `repos`.
- **Worktrees are per run, not per step.** With a workflow worktree every
  bound Git repository gets one, whatever the entries mount.
- **Publishing.** Automatic merge, push, pull request and CI polling act on
  the primary only. `commit_changes` commits in its `repo` only. A secondary
  is pushed or gets a pull request only through its own entry with a
  `publication` block and this run's consent.
- **Run summary.** A project workflow ends with one line per repository, in
  binding order, each beginning `Repository <slug>:` and stating one of:
  `published branch <branch> at <short head>[, pull request <url>][; <new commits|uncommitted changes|new commits and uncommitted changes> since publication]; retained at <path>`,
  `retained at <path> (branch <branch>; <uncommitted changes|new commits|new commits and uncommitted changes|unchanged>); not merged, pushed or published`,
  `publication denied (<reason>)[; branch <branch> was published earlier at <short head>]; retained at <path>`,
  `publication failed[; branch <branch> was published earlier at <short head>]; retained at <path>`,
  `unchanged; worktree removed`, or `no publication requested`.
  Secondary publication outcomes are per repository: a denied or failed one
  is a warning and does not change the run's result or the primary's
  finalization. A pull request is reported only for a pushed head.
  The primary's line reports its usual merge/push/PR result. A run that kept
  any secondary checkout says so in its final status line as well.
- **Cancellation** never publishes any repository and lists the checkouts it
  kept, including when an interrupted cancellation is finished later.
- **Names.** Every bound repository is suggested the same readable name; the
  project's name is never part of it. Each repository's branch and worktree
  name can be changed independently in the initial review, and a conflict in
  any repository, including a secondary only, is shown with a suffixed
  suggestion that is free in all of them.
- **One invocation per run.** A second invocation for a run whose worktrees
  are in use fails with `workflow_run_in_progress` before preparing anything.
  Recreate discards the run's existing worktrees and branches in every bound
  repository. All are checked before deletion; a locked or unverifiable checkout or
  unexpected branch refuses recreation (`project_worktree_recreate_blocked`).
  Resume refuses a worktree on another branch (`project_worktree_branch_mismatch`).

### Overlays and context scopes

- `context(<scope>[:ro|:rw])` scopes are `global`, `project`, `repo` and
  `workflow`; the default permission is read-write and `:ro` makes the
  mount read-only. When several sources name the same scope, the first
  source's permission is used. Mount and prompt order is global, project,
  repo, workflow.
- `context(project)` is knowledge shared across a project's repositories
  and sessions, at `/awman/context/project`. It requires a named project
  and fails preflight in the Default project with a scope error. It
  accepts no key. It is unrelated to the `/awman/project` setup mount.
- `context(repo)` keeps its identity and its `/awman/context/repo` path
  for the primary repository, including `context(repo@<key>)`. In a named
  project it also mounts each other repository's context at
  `/awman/context/repos/<slug>` with the same permission, and the context
  guidance lists that mapping.
- In a named project, repositories are at `/workspace/repos/<slug>` and,
  with project-owned setup, the project folder is at `/awman/project`. A
  directory overlay may not target, contain or sit inside any of those
  paths.

### Skill sources and collision warnings

The rules are in `aspec/architecture/security.md` ("Prelaunch worktree cleanup and project
skills"). This section fixes the names users see.

- **`skills.setupDir`** is an ordinary configuration key: a string, default unset, allowed in
  the repository, project and global config files (not task config, no environment variable or
  flag). It names the folder of the primary repository that supplies a named project's setup
  skills, relative to the repository root, for example `.agents/skills`. The value must be a
  normalised relative path of at most 255 bytes: non-empty, no `.` or `..` component, not absolute, no backslash or
  control character. `config set` and file validation reject anything else and name the key.
  `config show` and `config get` report it with its layer like any other key. It has no effect
  with project-owned setup (`<project>/.awman/skills` is used) or in a Default session.
- **Setup-source order** for a project that uses primary-repository setup: `skills.setupDir`
  when set, then the launched agent's `repo_skill_discovery` folders in order, then
  `.agents/skills`. The first one that exists is used. `.claude/skills` has no special standing:
  it is used when the agent declares it (Claude does) or when `skills.setupDir` names it.
- **`settings.repo_skill_discovery`** in a custom agent definition is an optional list of the
  repository-relative folders that agent's CLI scans for skills, most preferred first, for
  example `[".pi/skills", ".agents/skills"]`. At most 64 entries are allowed. Each is a
  non-empty normalized relative path of at most 1024 bytes, with no absolute or drive-qualified
  path, `.`, `..`, empty components, backslashes or control characters; filesystem links are
  never followed. It feeds the setup-source order and makes warnings precise; it never
  hides a folder. Editing it invalidates existing approval under the normal definition trust
  rules, like any other edit.
  A definition without it is checked against awman's known folder names, for warnings only.
- **Warnings, never refusals.** A collision requires distinct sources sharing an effective
  directory-based skill name, not merely another folder or an empty selected source. A collision
  never blocks or delays launch, asks for approval, changes admission, or changes success or
  exit status, on Default sessions, named projects, workflows, squads or queued jobs. For each
  named-project agent launch all observed collisions are aggregated into exactly one `Warning`
  UserMessage with the stable `skill collision:` prefix, before agent start. It names all observed
  skills, sources, paths and repositories, the awman winner or the agent's own precedence for
  repository discovery, and applicable remedies once per group. It never suggests
  `skills.setupDir` for project-owned settings. The shared sink delivers the same report to TUI,
  CLI stderr and API events; stdout/JSON is unchanged. Missing configured paths, unsafe paths,
  incomplete inventories and missing capabilities have separate diagnostics without that prefix.
  Incomplete inventory is non-blocking and cannot prove absence of collisions. Reports omit skill
  bodies, secrets and unsanitized control characters.
- Project setup, readiness and ordinary launch do not create `.awman/skills`. Authored
  `<name>/SKILL.md` content activates delivery; missing, empty or skill-less selected paths
  produce no automatic carrier or mount. Existing directories remain untouched. Explicit global
  and library overlays resolve independently. Repository folders remain visible without masks.
- `new skill` and `edit skill` in a named project with primary-repository setup use the folder
  the setup-source order selects for the authoring agent. When none exists yet, `new skill`
  creates the first candidate: `skills.setupDir` when set, else the agent's first
  `repo_skill_discovery` folder, else `.agents/skills`. Default sessions and `--global` are
  unchanged.
- `new agent <name> --from <example>` accepts `crush`, `maki` and `pi`. The `pi` example
  declares `repo_skill_discovery = [".pi/skills", ".agents/skills"]`.

### Custom agents in named projects

- **Any approved definition, either setup source.** An approved global or setup-local custom
  agent launches from a project tab (default-agent chat, `chat --agent`, `exec prompt`, workflow
  steps) with primary-repository or project-owned setup. A definition that uses
  `image.dockerfile` needs no copy inside the project: the image is built from
  `<setup root>/.awman/Dockerfile.<agent>`, and with project-owned setup the project context
  names it as `/awman/project/.awman/Dockerfile.<agent>`.
- **`settings.host_paths`** in a custom agent definition is an optional list of the files and
  folders of `settings.host_dir` to copy into the session, for example
  `host_paths = ["settings.json", "models.json", "extensions"]`. Omitted, the whole directory is
  copied as before. A listed folder is copied whole; anything not listed is skipped without
  being read, so history, caches, links or sockets elsewhere in the directory do not affect
  the launch. An empty list copies nothing and still gives the agent a private writable
  directory. A listed path that does not exist is skipped. It requires `settings.host_dir`. At
  most 64 entries are allowed; each is a non-empty normalized relative path of at most 1024
  bytes with no absolute or drive-qualified path, `.`, `..`, empty components, backslashes or
  control characters, and `<host_dir>/<entry>` must not be on the host directory deny-list. An
  entry may not repeat or lie inside another entry. Entries are literal paths, not patterns.
  The copy budgets and the file checks still apply to what is listed; an unsafe listed
  entry refuses the launch and names the entry. `agents.hostSettings.overrides.<agent>.exclude`
  can leave listed content out for a launch but can never add to the list ("Host settings copy
  budgets and recovery"). Editing the list invalidates existing
  approval, and the approval review shows it.
- **Settings and skills destinations.** The settings directory is writable and delivered
  skills are read-only. With nothing to deliver no skill mount is made, whatever
  `settings.skills_dir` is. With skills to deliver in a named project, `settings.skills_dir`
  must be separate from `settings.host_dir` or nested inside it. Otherwise the launch is
  refused before any image is prepared (exit 2):

  ```
  skill_destination_conflict: agent '<agent>' delivers skills to ~/<skills_dir> (settings.skills_dir), which <is|contains> its settings directory ~/<host_dir> (settings.host_dir); read-only skills would hide the writable settings. Set settings.skills_dir to a separate directory, or to one nested inside the settings directory (for example "<host_dir>/skills").
  ```
- **Explicit skills need a destination.** A named `skill(...)` overlay, or a bulk
  request that resolves skills needing delivery, for an agent without `settings.skills_dir` is
  refused before any image is prepared (exit 2):

  ```
  skill_delivery_unsupported: agent '<agent>' cannot receive <skill(NAME), ...>: its definition sets no settings.skills_dir. Remove the overlay, or set settings.skills_dir in the agent definition.
  ```
- **Image names.** An agent's image is `awman-<repository>-<agent>:latest`, or
  `awman-project-<dir name>-<id prefix>-<agent>:latest` with project-owned setup. A name that
  is not itself a valid image name component (for example one ending in `-` or `_`) is written
  as `<readable stem>.<12 hex digits>`, derived from the exact name, so `pi`, `pi-` and `pi_`
  have three different images. Such agents were built under a different or shared name by
  earlier versions: awman rebuilds them under the new name on the next launch or
  `awman ready --agent <name> --build`, and leaves the earlier image in place. It can be
  removed with the runtime's image command (`docker image rm <reference>`).
- **Project names.** Every project name that can be created (up to 64 characters, any
  script) is delivered in the project context; a long non-ASCII name never fails a launch.

### Host settings copy budgets and recovery

awman copies an agent's selected host settings into every session and never copies part of
them. The copy has a byte budget and an entry budget per settings root, and a per-agent list of
excluded paths. The same keys, the same refusal and the same recovery apply to every built-in
and custom agent.

**Configuration.**

| Key | Default | Notes |
|---|---|---|
| `agents.hostSettings.maxBytes` | `128MiB` | Size with a binary unit, `1KiB` to `64GiB`. |
| `agents.hostSettings.maxEntries` | `5000` | Whole number, 1 to 1,000,000. |
| `agents.hostSettings.overrides.<agent>.maxBytes` | unset | Replaces the common value for that agent. |
| `agents.hostSettings.overrides.<agent>.maxEntries` | unset | Replaces the common value for that agent. |
| `agents.hostSettings.overrides.<agent>.exclude` | `[]` | HOME-relative literal paths, comma-separated on `--set`, the environment and `config set`. |

- The keys are valid in the global, project and repo files, as environment overrides and as
  `--set`. Normal precedence applies; a default session has no project level and project-owned
  setup has no repo level. A squad task file does not accept them.
- `<agent>` is the agent's name as used with `--agent`. Setting one agent's value never changes
  another agent's, or that agent's other values, at any layer. Custom names use the definition's
  full 1–64 character stem grammar, including in environment and invocation overrides.
- `exclude` is replaced as a whole by the highest layer that sets it; it is never merged with a
  lower list. An empty list (`exclude=` on `--set`, `[]` in a file) clears lower lists.
  `config unset` at a layer makes that layer inherit again.
- An exclusion names a file or a folder (the folder and everything in it), for example
  `.codex/plugins/cache`. It is a literal path: no patterns, no `.` or `..`, no absolute path,
  backslash, control character or comma; no entry may repeat or contain another; at most 64
  entries. It must be at or below one of the launched agent's settings directories; a launch
  whose list names anything else is refused (exit 2) naming the entry, the key and its layer. A
  path that does not exist is accepted and has no effect until it does.
- `config show` and `config get` report each value with its layer. Launch output never lists
  excluded paths; a launch that applies exclusions says so once, as an `Info` message naming
  the agent, the number of excluded paths and the key.

**The refusal.** A selection over a budget stops the launch before any agent starts, with code
`host_settings_budget_exceeded`. The message is the same text in every frontend, names no key
of a particular frontend, and states: the agent and the settings root; which budget was exceeded
(size or entries); the limit, its key and the layer it came from; that awman refuses a partial
copy; and the two remedies as `awman` commands. The path at which counting stopped may be shown
as context and is never described as the cause.

```
host_settings_budget_exceeded: codex host settings (~/.codex) are larger than the 128MiB copy limit (agents.hostSettings.maxBytes, default). awman copies the selected settings into each session and refuses a partial copy. Raise the limit for this agent with `--set agents.hostSettings.overrides.codex.maxBytes=256MiB`, or leave a path out with `--set agents.hostSettings.overrides.codex.exclude=<path>`; `awman config set` saves either.
```

**Interactive recovery.** In the TUI, the interactive CLI and a CLI relayed through the daemon,
the refusal opens a recovery question instead of ending the command. Layer 2 supplies every
title, body, key, label, availability and validation message; the frontends lay them out. The
question keeps the original command, task and options, and the launch continues from the same
point when a retry succeeds.

- **Overview.** Shows the refusal facts, each settings root with what was observed (marked
  `at least` when the observation is partial), the effective limits and exclusions with their
  layers, and the pending changes, if any. For multiple roots, show the aggregate observed
  lower bound (including how many roots have observations) and the proposed aggregate byte
  bound for disk planning; generated files and temporary overhead are additional. Choices,
  in this order and with these keys:

  | Key | Choice | Offered |
  |---|---|---|
  | `s` | Show what uses the space | always |
  | `l` | Change the limits | always |
  | `x` | Choose paths to leave out | always |
  | `o` | Retry once with these changes | when there are pending changes |
  | `v` | Save for `<agent>` and retry | when changes are pending and the caller can save to a session scope |
  | `r` | Retry without changes | always |
  | Esc | Cancel | always |

  Unavailable choices are shown with the reason. Esc and Ctrl-C cancel the launch (exit 130);
  nothing is written and staging is removed.
- **Sizes.** One directory level at a time: a row per file or folder with its logical size and
  entry count, largest first, then the largest files seen below this level. Sizes use binary
  units with one decimal; counts use thousands separators. Rows already proposed for exclusion
  are marked. A partial inventory is headed `Partial: sizes are lower bounds` and gives no
  total. Actions on a row: open a folder (`o`, or Enter in the TUI), toggle it in the proposed
  exclusions (`x`), go up (`u`), finish (Enter in the CLI, Esc in the TUI). In the CLI a row
  action is its key followed by the row number (`x3`). During a slow measurement Esc stops inspection
  and returns to the overview with the counts gathered so far. Ctrl-C cancels the launch.
- **Limits.** Two text questions, size then entries. Each shows the current value and its
  layer and a suggestion: from a complete inventory, the observed amount plus at least 25%
  headroom rounded up to a multiple of 64 MiB (or 1,000 entries); from a partial one, twice the
  current limit, labelled `provisional`. A limit that was not the one exceeded is suggested as
  kept (`keep <value>`) unless a complete inventory shows it would be exceeded next. An empty
  answer keeps the current value, also after an invalid answer. An invalid answer is asked
  again quoting the typed text with the reason; the TUI box opens on the typed text so it can be
  corrected in place, and Enter in the CLI keeps the current value instead of resubmitting it. The overview then states the
  consequence: up to the new size is copied for each settings root on every launch of this
  agent, with the estimated copy size where it is known.
- **Exclusions.** Selecting a row or typing a path (`a`) adds it to a proposed list; nothing is
  left out until a retry. A typed path may be written as the views show it, with a leading `~/`
  and a trailing `/`; an empty answer returns to the list, and a rejected path is asked again
  with a plain reason (for example that it is not inside the agent's settings directories). The list shown is the whole resulting list: the effective entries
  with their layer and the proposed ones. Entries can be removed (`d` and the entry number).
  The question always carries this warning: `Excluded paths are not copied into the session.
  They may hold plugins, credentials or permission rules; awman cannot tell. Nothing is deleted
  from your computer.` Where the inventory covers an entry, the remaining size is shown. No
  entry is ever preselected.
- **Retry once.** Applies the pending changes to this launch and to later launches of the same
  agent in the same command (a workflow's later steps); nothing is written.
- **Save and retry.** Asks where to save: `g` global, `r` this repository, `p` the named
  project, each with its file path, listing only scopes available to the caller in
  this session. Saving can create a missing config file. A filesystem permission
  error is reported at save time. A scope where a higher layer already sets a key is offered with
  `overridden by <layer>` and saving there is followed by a notice that the retry uses the reviewed
  values for this invocation. The higher layer still wins on subsequent invocations. Then a review shows the exact keys and values to be written and the file;
  Enter saves; `n` or Esc returns without writing, and the overview then says that nothing was
  saved. Only `agents.hostSettings.overrides.<agent>` keys
  are written. On success one `Success` message names the file. On failure an `Error` message
  gives the reason, says that nothing was saved, and the overview returns with `o` still
  available.
- **After a retry.** Success prints one `Info` line (`<agent> host settings copied with <what
  changed>`) and the launch proceeds. A second budget failure returns to the overview, which
  first says that the retry was refused too, with the new figures and the pending changes kept; awman never raises a limit by itself. Any other
  failure ends the launch with its own error.

**Unattended.** `--headless`, `--json`, the HTTP API, workers, squad runs and queued jobs never
ask. The launch fails immediately with exit code 2 and the refusal above. The structured
failure carries `code: "host_settings_budget_exceeded"` and a `details` object:

```json
{
  "agent": "codex",
  "root": ".codex",
  "dimension": "bytes",
  "limit": 134217728,
  "limit_key": "agents.hostSettings.maxBytes",
  "limit_source": "default",
  "observed_bytes": 134912000,
  "observed_entries": 2210,
  "observations_complete": false,
  "crossing_path": ".codex/skills/.system/example.md",
  "policy": {"max_bytes": 134217728, "max_bytes_source": "default", "max_entries": 5000, "max_entries_source": "default", "exclude": [], "exclude_source": "default"},
  "inventory": {"complete": true, "path": ".codex", "rows": [{"path": ".codex/plugins", "kind": "directory", "bytes": 33554432, "entries": 812}], "largest_files": []},
  "remediation": {
    "raise_limit": ["awman", "chat", "--set", "agents.hostSettings.overrides.codex.maxBytes=256MiB"],
    "exclude": ["awman", "chat", "--set", "agents.hostSettings.overrides.codex.exclude=<path>"],
    "save": ["awman", "config", "set", "agents.hostSettings.overrides.codex.maxBytes", "256MiB"]
  }
}
```

Sizes are bytes; `limit_source` and `exclude_source` are layer names. `inventory` is bounded
and may be absent or `complete: false`. At the maximum for the exceeded limit, the
question states the maximum, `raise_limit` is empty, and `save` names the exclusion
list. If the list already contains 64 paths, `<reviewed-list>` represents the whole
replacement list. Remediation commands repeat the active command path and
the agent, and only arguments that are safe to repeat: never a prompt, a secret, an environment
value or a file's content. The `--json` CLI prints `error`, `code` and `details`; the API result
carries the same `code` and `details` in its failure. Explicit configuration is sufficient: a
launch whose effective limits and exclusions fit proceeds without any question in every mode.
`--yes`, yolo and agent auto-approval never raise a limit or exclude a path. Other failures of
the copy keep their own class (a refused entry or an I/O failure is exit 1; a cancel is 130).

## Runtime and image-source configuration

User-facing labels and explanations call the embedded backend the "builtin
runtime". Dependency names belong in internal implementation details and the attribution at the bottom of the runtimes documentation. The
hostname for host ports is `host.awman.internal` on every runtime that has one;
`host.builtin.internal` stays an alias on builtin. `network.hostPorts` lists the ports.
Builtin enforces the list. Docker and Apple Containers do not, and `awman config` and the
docs must say so wherever they show the key. `runtime.builtin.network.hostPorts` is its
deprecated name: it works, warns once, and loses to the new key in the same file.

`runtime.kind` selects `docker` (default), `apple` or `builtin`. `builtin` is
experimental. The builtin microVM is an experimental
preview on macOS Apple Silicon and Linux x86_64 GNU builds with read/write
`/dev/kvm` access; Linux ARM64 remains gated. Unsupported hosts fail explicitly
without substituting another runtime. Unknown values are rejected, never
silently mapped to Docker. The removed Docker Sandboxes spellings `sbx` and
`docker-sbx-experimental` are refused from every source (config file,
`AWMAN_RUNTIME_KIND`, `--set`, `config set`) before any runtime, daemon or
agent work, with exit code 2 and one removal message that names the file or
variable, the key and the value and points at the global repair command. They
are never mapped to another runtime. The TUI shows the same message in a fatal
startup modal; headless, API and worker launches report it as a startup error.

`awman config set runtime.kind <value> --global` (and `config unset runtime.kind
--global`) is a configuration-only path: it starts no session, runtime, daemon,
host-agent ping or credential refresh, so it repairs a file holding a removed
value. It validates the whole candidate global file, changes only
`runtime.kind`, keeps other settings, saves a valid choice without booting it,
refuses and writes nothing when the value or any other setting is invalid, and
warns when `AWMAN_RUNTIME_KIND` is set (it is never overridden). Configuration
uses the nested `runtime` object:

```json
{
  "runtime": {
    "kind": "builtin",
    "builtin": {
      "imageSource": { "type": "registry", "registry": "ghcr.io" }
    }
  }
}
```

`runtime.kind`, `runtime.builtin.stateDir` and `agents.auth.refresh.*` are
process-scoped and global-only: a repository or project config file that sets
one is a configuration error. Every process resolves them at startup; a command-local override that differs from the
running process is refused and requires restarting with the requested value.
`runtime.builtin.stateDir` resolves from `AWMAN_RUNTIME_BUILTIN_STATE_DIR`,
then global config, then `<data home>/builtin`. Other builtin settings, including `network`,
`vcpus`, `memory`, `rootDisk`, `mountQuota`, image sources, images,
registries and `builder.enabled`, are session-scoped and resolve from each
session's effective config. Repository values override global values by key;
a repository network policy may narrow but never widen the global policy.
Workflow worktree sessions retain the invoking session's repo settings.

Image building is opt-in with `runtime.builtin.builder.enabled` (default
false). The builder can build only through the local Docker Engine selected by
`docker-local` (Unix socket) or the Apple Containers store selected by
`apple-local`, and imports from that same source. Registry, archive, remote
Docker and unconfigured sources do not select a builder. `ready` and API
session setup may build when their policy permits; workflow preflight, dynamic
workflow and squad evaluation use import-only policy and do not build. `awman
init` uses the configured runtime's build operation and does not build through
the builtin runtime; initialize with Docker or Apple Containers, then select
builtin.

The builtin block supports `stateDir`, `vcpus` (default 2), `memory` (default
`4GiB`, minimum `128MiB`), `rootDisk` (default `30GiB`, minimum `256MiB`),
`mountQuota` (default `30GiB`, minimum `1MiB`), `imageSource`, per-image `images`,
per-host `registries`, `builder.enabled`, and `network` (`public`, `allowlist`,
or `none`; optional `allow`; the deprecated `hostPorts`; global-only `nameservers` and
`trustHostCas`).

```json
{
  "runtime": {
    "kind": "builtin",
    "builtin": {
      "vcpus": 2,
      "memory": "4GiB",
      "imageSource": { "type": "registry", "registry": "ghcr.io" },
      "images": {
        "awman-agent:latest": { "type": "archive", "path": "/images/agent.oci.tar" }
      }
    }
  }
}
```

Image source objects use one explicit `type`: `registry`, `docker-local`,
`apple-local`, or `archive`. Registry settings may select anonymous, named
environment variables, OS keychain, or Docker-config credentials and may
declare per-host CA/insecure-registry settings. Docker-local settings may
select a local or remote Engine endpoint and TLS files. Apple-local acquisition
(macOS) is an in-process, version-gated XPC bridge to the Apple Containers
image helper: it refuses service releases outside the pinned list, never runs
the `container` CLI or reads the private store, and validates the export like
any other archive. Off macOS, or without the bridge, it is reported blocked.
`runtime.builtin.builder.enabled` defaults to false. When enabled, `ready` may build
only through the local Docker Engine or Apple Containers store selected by
that image's resolved source, then imports from that same source. Registry,
archive, remote Docker, and unconfigured sources do not select a builder.
Incompatible requested builds warn and retain normal source import behavior.
API session setup may build a missing compatible-source image. `chat`,
`exec prompt`, workflow preflight (static and dynamic), and squad evaluation
acquire images from the selected source and never build through builtin. On
Docker and Apple Containers, squad evaluation prepares its task-pool images
before the leader starts, reusing fresh images and rebuilding stale or
unlabelled ones. A failed refresh keeps the installed image and records a
stale-image warning for the run. The workflow prerequisite review reports
pending preparation using the same input hashes, including generated recipes
and project-image dependencies. With the builder disabled a launch never
acquires.
These checks re-acquire an image that is present but was imported from a different
source than the one now resolved, so an image they accept is the one `ready`
would have accepted. Like `ready`, they refuse to import a default source that
names a single image (an archive or a fixed reference) for any agent other than
the configured default one. The builtin backend does not silently choose another
source or change the selected execution runtime.

An agent that lacks an allowed/disallowed-tools flag is rejected with a
configuration error on every available runtime (Docker, Apple Containers and builtin),
rather than launching with the tool restriction silently dropped. The effective
`yoloDisallowedTools` list is such a restriction on every yolo-mode launch (any
frontend, any workflow step): it is added to the launch's disallowed tools, and
an agent that cannot deliver it is refused with an error naming the setting.

Before a workflow starts, agent images join credentials and tools in one
prerequisite review. Static workflows resolve step, workflow and configured
agent defaults; a step with no resolved agent is rejected during preflight.
Fresh dynamic workflows include the leader and every agent offered to it;
resume checks the saved workflow's agents. Continuing the review approves
preparation of the listed images before any agent starts. Hosts with nobody
to ask use their headless profile. Building runtimes provision missing agent
Dockerfiles and require the project image; the importing runtime keeps
their own image preparation. There is no separate image dialog or post-leader
build pass. Generation may only narrow the prepared scope.

The internal `awman machine …` first-argument route is reserved for the
same-executable microVM worker and is not a public command. Existing runtime
selection commands and config editing follow the command catalogue; typed
image-source maps are edited in config rather than guessed from Docker CLI
flags. The builtin runtime rejects ambient `MSB_PATH`,
`MSB_LIBKRUNFW_PATH`, `MSB_AGENTD_PATH`, `MSB_HOME`, `MSB_BACKEND`,
`MSB_CONFIG_PATH`, `MSB_PROFILE`, `MSB_CACHE_DIR`, `MSB_SANDBOXES_DIR`,
`MSB_VOLUMES_DIR`, `MSB_SNAPSHOTS_DIR`, `MSB_LOGS_DIR`, or `MSB_SECRETS_DIR`
overrides instead of loading an installed runtime.



## Native modes, preparation and automation options

- **Starting mode and filesystem access are separate options.** `--plan` selects
  only the agent's native starting mode (every first-party agent except `aw`,
  which has no plan mode and refuses `--plan`, declares a mapping: Claude
  `--permission-mode plan`; Codex `--sandbox read-only`; OpenCode 1.x `--agent
  plan`; OpenCode 2.x a private `default_agent` setting interactively and `--agent
  plan` headlessly; Cursor `--mode plan`; Copilot `--plan`; Cline `--plan`;
  Antigravity `--mode plan`). `--read-only-workspace` (on `chat`, `exec prompt`,
  `exec workflow`) selects only a read-only workspace mount. Neither reads the
  other's input; all four combinations are valid, and awman adds no mode lock, so
  provider mode transitions in the same container stay available. An explicit
  `--plan` conflicts with explicit `--auto` and `--yolo`; an inherited yolo/auto
  level is suppressed with a notice. `--yolo` has one meaning for every agent,
  including `aw`, Cursor and OpenCode 2.x: a yolo implied by the API or worker
  default, `--dynamic` or Squad acts like an explicit one. Pulled worker jobs
  always state `--yolo` or `--yolo=false` themselves. An agent without an
  equivalent of `--auto` refuses an explicit `--auto` (`agent_mode_unsupported`);
  a defaulted one is not applied, with a warning. The same rule covers a mode that
  only this launch cannot deliver: an interactive OpenCode 2.x session with
  `--model` uses an interface without mode flags, so an explicit `--yolo` is
  refused there and an implied one is not applied, with the warning. A route that
  cannot deliver the mode (custom agent without a `[modes]` delivery, an ACP agent
  that cannot select a mode, a runtime that cannot carry it) is refused with
  `native_capability_unavailable` before image setup; a contradictory provider
  selector in `--agent-flag`, `agents.flags` or mounted configuration is
  `agent_mode_conflict` (usage error), and a mode the agent cannot honour at all
  (OpenCode 1.x `--yolo`) is `agent_mode_unsupported` (usage error, exit 2, stage
  `preflight`). A custom agent whose definition sets `workspace.projects = false`
  is refused in every named-project launch with `agent_projects_disabled` (exit 2,
  stage `preflight`, HTTP 409) before any worktree, image, credential or container
  exists. A saved-but-unapplied capacity increase is `capacity_saved_not_applied`
  (exit 1, HTTP 409): the saved limits stay and the message names the reload
  command. A relayed remote failure keeps the host's `code` and exit value; an
  unfamiliar code stays intact and maps to HTTP 500. A daemon that refuses to
  start a frontend's instance sends the start failure's exit value in the refusal
  body's optional `exit_code` field beside `{code, error}`; a client that receives
  none (an older daemon) uses 1. A refused queue pick is `taken` or `ineligible`
  (HTTP 409), or `queue_pick_failed`.
- **`ready --prepare-only`** selects image-only preparation: runtime and
  definition-trust checks, image inspect/build/import and registry auth remain;
  the host agent ping, credential-health read, refresh and audit never run, so
  authentication is reported `not_checked`. It conflicts with `--refresh` and
  composes with `--agent`, `--build`, `--no-cache`, `--headless` and `--json`
  (`preparation_policy`, `images_ready`, `authentication` in the result). The
  security spec's host-ping exception does not apply to it.
- **`--settings-profile NAME`, `--agent-session ID`,
  `--automation[=auto|require_full]`** are explicit invocation intent with no
  global default. NAME is a validated name, never a path. `--agent-session` and
  `--automation` require `--settings-profile`; `--agent-session` is not an awman
  session ID and never selects "latest". ID is the full native ID; for aw, also a
  prefix of at least eight characters that matches exactly one session of the
  selected profile. `--automation` is a catalogue enum with an optional value and
  missing-value default `auto`; an explicit value uses `=` only (a following token
  is never consumed), unknown/empty/conflicting values fail before preparation,
  and the result reports `flags_applied.automation` as `auto|require_full|null`.
  Optional-valued enums are a catalogue feature (`FlagKind::OptionalEnum`) shared
  by CLI, TUI and API parsing, not clap-only. `chat --automation` starts an idle
  terminal and rejects headless; `exec prompt` always needs a nonblank task,
  including with `--automation --interactive`, and refuses an empty one (exit 2)
  with a hint to use `chat --automation`.
- **Admission and ready semantics.** `--automation=require_full` snapshots
  `minimum_status_support = full` and is checked under the execution lock
  immediately before each automated task delivery, never against a cached
  answer; it is an admission guarantee, not a completion guarantee.
  Version metadata never gates launch (only a confirmed wrong OpenCode major
  does). Readiness for a task comes from the agent's actual native interfaces
  or OSC reports; `status_support_insufficient`, `startup_timeout` and
  `agent_not_ready` describe refusals, and an uncertain delivery is never
  retried.
- **Timeouts** are config keys, not flags: `agents.automation.startupTimeout`
  (120s), `cancelTimeout` (20s) and `outputDrainTimeout` (5s, at most the cancel
  timeout), each 1s–1h, snapshotted at launch. `agents.stuckTimeout` stays advisory.
- **Credential updates.** Each agent's credential has one refresh owner; awman
  never starts a second refresher. Live replacement and restart-based rotation are
  discoverable per agent through the capability declarations and are advertised
  only when implemented and evidenced; currently neither is advertised and a
  restart request is refused before the agent is stopped.
### Named private agent settings and native resume

`chat` and `exec prompt` accept `--settings-profile NAME` and `--agent-session ID`.
`exec workflow` accepts `--settings-profile NAME`, overridden by a step's
`settings_profile`. Names bind to the invoking repository and provider; selection
alone does not resume. The native ID requires a selected profile, its manifest
record and retained provider history. For aw, whose IDs are UUIDs, a prefix of
eight or more characters is resolved to the full ID within that profile before
anything else uses it. Refused with `native_resume_unsupported`: an ID or prefix
that is shorter or not a lowercase UUID (`use a lowercase session ID of the
selected profile, or its first 8 or more characters`), one without a match
(`settings profile NAME has no session …`) and one with several (`… names more
than one session of settings profile NAME: … Use more characters`, listing them).
No other profile is searched. No `--native-session` alias exists.
Provider resume argv uses the definition's route selector and the shared argv
builder. Command projections report `settings_profile` and `agent_session`,
independently of the awman `session_id`.

`agents profile list [--agent NAME] [--json]`, `delete NAME --agent NAME --yes
[--json]`, and `close NAME --agent NAME [--json]` are local data operations with
no image requirement. Daemon use requires the authenticated owner on the local
listener, rechecked on queued execution; network and relay callers are
refused. Listing exposes state and counts, never native IDs, host paths or history.
Deletion requires inactive state under the lease. Close is idempotent for inactive
profiles; it cannot displace a live awman lease. Runtime uncertainty preserves
closing state, blocking both deletion and another writer.

Antigravity profiles retain the CLI preferences (`model`, `modelProvider`,
`colorScheme`, `lightColorScheme`, `darkColorScheme`, `toolPermission: "strict"`,
restrictive rules) from `.gemini/antigravity-cli/settings.json`, the legacy
`.gemini/settings.json` input, and the boolean completion fields of
`.gemini/antigravity-cli/cache/onboarding.json` exactly as saved (false and absent
are preserved; nothing is defaulted or derived). A profile saved with an older
Antigravity layout is refused (`native_resume_unsupported`) with text telling the user
to use a new profile name seeded from completed setup; the old profile and history are
kept, and nothing is migrated, reseeded or deleted.

Antigravity setup-required: for a container launch that supplies a task to an
interactive session (workflow steps, prompted sessions), the default Google sign-in
route with a staged consumer credential, and an absent/excluded onboarding record or
all three completion flags false, the launch fails before task delivery with
`antigravity_setup_required` (stage `preflight`, exit code 2, HTTP 409). The message
names the host settings source or profile and how to complete setup; it never
contains settings contents. Blank interactive chat and `--print`/headless runs are
not refused by the marker; partial, empty, future-only or conflicting records, explicit
`modelProvider`, and a missing staged credential are unrecognized and left to
Antigravity's own behavior; they are never reported complete, and a task-supplying
interactive launch on the consumer route logs a warning that setup could not be confirmed.
A malformed record is a settings error on every route, naming its source (host path or
profile) without its contents.
The check runs once in shared engine preparation against the effective private
settings; no host agent is started and no consent is supplied.

### The aw built-in

`aw` is selectable wherever a built-in agent is (`--agent aw`, `agent = "aw"`,
workflow steps, the TUI pickers). It needs a manifest the user created (normally
with `aw init` on the host) and keys delivered by explicit `env(NAME)`/secret
overlays; awman ships no manifest and runs no first-use setup. aw itself is not
required on the host: it is one way to create the manifest there.

| awman input | aw argv / effect |
|---|---|
| `chat` (blank) | `aw` (native chat; never `-s`/`--stdio`) |
| seeded chat, interactive task | `aw --message TEXT` |
| `exec prompt`, headless step | `aw -p TEXT` (text output: answer on stdout, tool activity on stderr) |
| the admitted manifest, every launch and resume | `-m PATH`, once, with the absolute container path |
| `--model NAME` | `--model NAME` |
| `--yolo`, explicit or implied | `--approval allow-all` (approves tool calls, not manifest widening or every question) |
| `--auto` | explicit: refused, `agent_mode_unsupported` (exit 2, stage `preflight`); defaulted: not applied, with a warning |
| `--plan` | refused: `agent_mode_unsupported` (exit 2, stage `preflight`); the message names `--read-only-workspace` |
| allowed/disallowed tools, including `agents.yolo.disallowedTools` | refused by the existing fail-closed rule; aw has no such flags |
| project description, read-only notice, other appended instructions | one element `--append-system=TEXT`; over the per-argument limit is a usage error (exit 2) |
| additional repositories and setup directories | repeatable `--add-dir DIR`; `/awman` once when the launch points the agent at awman-managed files |
| `--agent-session ID --settings-profile NAME` | `--resume FULL-ID`, no task replay |

- **Manifest choice (new session).** `-m`/`--manifest`/`--manifest=` in agent
  flags, then `AW_MANIFEST` in the launch environment (a path if it contains `/`
  or ends `.toml`, otherwise a name), then `aw.toml` in the working directory,
  then the host aw home's `manifests/default.toml`. Paths are container paths,
  absolute or relative to the working directory. `..` in a selector is resolved
  before the mount check, so `-m ../x.toml` works within the workspace; a
  manifest's own hook and plugin paths may only lead with `..`. A missing explicit
  target is an error. awman passes the admitted choice to aw itself; a user
  selector is not forwarded a second time. A positional manifest name (`aw run
  NAME`) is not synthesized.
- **Hook flags.** `--model`, `--approval` and `--append-system` belong to the
  manifest's hooks. If the manifest removed the hook or hid the flag, aw's own
  error is shown unchanged; awman does not drop the request and continue, and
  does not probe a version.
- **Slash input.** A seed that is a known `/command` runs it; `-p` text is plain
  task text; guarded automation rejects a leading `/`.
- **Conflicts.** Agent flags that contradict the route, resume ownership, the
  permission mode or awman-owned selectors are `agent_mode_conflict` (usage
  error); the message names the offending token. `--approval ask` and `--approval
  allowlist` are accepted as agent flags while no yolo, explicit or implied, is in
  effect. Any other value, or either one with yolo, is refused: `choose ask or
  allowlist here, and not together with --yolo. Only --yolo allows everything`. A
  word after a long option is that option's value, whatever it says. A word that is
  left over (after a switch of aw's own, or at the start) is refused whatever it
  says: `"run" is not an option or its value. Use --manifest for a path or
  AW_MANIFEST for a name`. With a settings profile, `--state-dir`,
  `--data-dir`, `AW_STATE_DIR`, `AW_DATA_DIR` and other selectors that move session
  state are refused; without one they are accepted. `HOME`, `AW_HOME`,
  `XDG_*_HOME`, `AW_CACHE_DIR` and `AW_DEV_COMPONENTS` in the launch environment,
  and `--cache-dir`, are refused on every launch.
- **Links.** Symbolic links in the workspace, in other mounts and in the user's aw
  home are refused.

Refusals, all before image preparation or agent creation on every route:

| Code | Exit | HTTP | Meaning |
|---|---|---|---|
| `aw_setup_missing` | 2 | 409 | no manifest for a new session; names the places it looked (`aw.toml` in the working directory, `manifests/default.toml` in `~/.aw` or `~/.config/aw`, without what `agents.hostSettings` excludes) and says that aw is needed on the host only to create the manifest. The hint that `~/.aw` wins over `~/.config/aw` appears only when `~/.aw` has no default manifest and `~/.config/aw` does |
| `aw_manifest_not_found` | 2 | 409 | an explicit selector names nothing; says who selected the path (flag and its configuration layer, or `AW_MANIFEST`) and that it is a container path |
| `aw_manifest_uninspectable` | 2 | 409 | a manifest or dependency that awman cannot inspect or map, or a launch that differs from the reviewed one though no file changed; names the path and the cause, with the remedy where the cause has one |
| `aw_manifest_unpinned_component` | 2 | 409 | a workspace-local component with no lock pin or `sha256`; names `aw update -m <manifest>` with the real path |
| `aw_manifest_untrusted` | 2 | 403 | approval missing or stale where nobody may be asked; names the refused manifest (also a selected kept fork), and `awman ready --agent aw` with the same agent flags, overlays and worktree |
| `aw_manifest_declined` | 1 | — | the reviewer said no; nothing falls back to the host default |
| `aw_manifest_changed` | 2 | 409 | an input changed between approval and container creation; names the file |

`aw_manifest_uninspectable` has a text for each cause: a TOML syntax error in a
manifest or lock (line and column only, never manifest content), more than 64
hooks or 32 plugins, a `plugin.json` without a readable name, two plugins with one
name, a mount over the container's aw home, state or cache, a wrong owner or mode,
a link, an oversized or special file, a path outside the mounts, and a launch that
differs from the reviewed one (`was reviewed for another launch: … differs. Run
the command again`): its flags, aw home, image home, mounts, working directory or
profile. Only the causes that links make mention links.

- **Review.** Every interactive launch (`chat`, `exec prompt`, `exec workflow`)
  and `awman ready --agent aw` show the shared exact-review dialog. It starts with
  the manifest path, how it was selected and the workspace the approval is for,
  then the permissions and the names of the variables each hook and plugin reads,
  then the configured agent flags and overlays, local components, plugin trees with
  executable entries and process configuration files, then the manifest text line
  by line with control characters escaped, and last the digests, including the
  sibling lock's or "absent". When the same manifest was approved before, the
  review shows only the lines that differ from that approval, with two lines of
  context (`Changed since your last approval (- before, + now):`). Inputs that
  match one of the last eight approvals do not ask. When a repository manifest has
  no lock, the review says that the first run writes one and that the next launch
  asks once more. `--yes` and `--yolo` never answer it; `--json`, headless, API,
  worker and squad routes never prompt.
- **Lock.** A launch warns whenever the selected manifest has no complete lock and
  names `aw update -m <manifest>` with the real path. This is a warning, also with
  `--read-only-workspace`, where it adds that aw cannot write the lock.
- **Secret names.** When a manifest names a variable the launch does not deliver,
  in a hook, in plugin hook configuration or in `permissions.env`, a warning names
  the hook and the overlay to add: `aw hook "model" needs ANTHROPIC_API_KEY, which
  this launch does not pass. Add --overlay "env(ANTHROPIC_API_KEY)".` When an
  overlay does name it, the warning says instead that the variable is not set on
  the host. It is shown once per workflow run, and on unattended routes too. The
  launch continues; aw's AW0114 is the failure if a hook needs it. Values are
  never printed.
- **Notices.** One line when the host sets `AW_MANIFEST` or `AW_FORK` and no
  overlay names it, so the launch does not use it, with the overlay that would pass
  it; not for `AW_MANIFEST` when another selector is given. One line when `AW_HOME` or
  `XDG_CONFIG_HOME` points at a home that awman does not follow; none when
  `AW_HOME` points at `~/.aw`.
- **`ready`.** `awman ready --agent aw` accepts the selectors of a launch:
  `--agent-flag`, `--overlay` (any overlay, used for the manifest check), and
  `--branch`, `--pr` or `--worktree`, so it inspects and approves what the launch
  would use. `--branch` and `--pr` create the worktree when it is missing, and the
  launch reuses it. With another agent or `--prepare-only` these options are a
  usage error, except the `docker()` overlay, which keeps its meaning. Full
  `ready` reports missing setup and undelivered secret names, keeps its
  image-preparation behaviour, and runs the host check `aw -p` under the aw
  environment policy. A check that is not made is shown as skipped with the
  reason: `aw: host check skipped (hook "shell" may run programs). This does not
  affect containers.` Other reasons are that a hook `may use files outside the
  working directory` or `has no component in the aw home`, that `the default
  manifest` `has plugins or too many hooks`, `sets its own paths` or `cannot be
  read`, that `there is no default manifest`, and that `the aw home` `is not apart
  from this workspace` or `cannot be read safely`. `aw: not installed on this
  machine. This does not affect containers.` is informational. A failed check
  prints `aw: error (run aw on this machine to see why)`, with aw's `AW0xxx` code
  after `error` when there is one. `ready --prepare-only` runs none of these
  checks.
- **Forks.** Fork mode is aw's own switch: `--fork` in the agent flags, or
  `AW_FORK=true` with an `env()` overlay. awman adds no flag. The fork is made at
  the first accepted manifest edit; until then the session uses the original. When
  the session ends, on every route, awman keeps each new fork and prints `aw: kept
  fork <name> for this worktree. Run it with
  --agent-flag=--manifest=/opt/awman/aw-forks/<name>.toml` A fork without a lock is not kept, with a
  message. When the launch chose a worktree (`--worktree`, `--branch`, `--pr`), the
  printed flags start with `--worktree PATH`, quoted for a shell, since the fork is
  kept for that worktree. Selecting a fork the worktree does not have fails
  `aw_manifest_not_found` and says to repeat the `--branch`, `--pr` or `--worktree`
  of the session that made it.
  - A kept fork runs only when it is selected with that flag, in the same worktree;
    `--fork` alone starts from the original. It is then reviewed like a workspace
    manifest: an interactive launch asks once, an unattended one fails
    `aw_manifest_untrusted` naming it.
  - The name is `<base>-fork-<n>`. For a workspace `aw.toml`, aw uses the name of
    its directory as the base, so a container names it `workspace-fork-1`.
  - The newest 20 forks per worktree are kept. Forks go when awman removes their
    worktree. Those of a worktree removed with plain Git stay until the user deletes
    their directory under `~/.awman/aw-forks`.
- **Automation.** aw advertises best-effort terminal automation from OSC 7501
  status only. `--automation=require_full` is refused with
  `status_support_insufficient`; structured headless automation is unavailable.
  In a workflow, done and idle (after work began) can complete a step, blocked
  never does, error and exit fail it, and Ctrl-C cancels. In one automation
  execution, `done` and `idle` both mean ready for the next task. API output for aw
  is text.
- **Profiles and resume.** A profile always keeps the conversation and nothing
  else. Manifests and plugins come fresh from the host each run. State that hooks
  saved is dropped, and the end of the run names those hooks; a resumed session
  therefore asks again instead of inheriting aw's "always" approvals, and skills
  are activated again. The exit prints, as far as they apply (the first two with
  at most 20 entries):
  - `These aw sessions were not kept. The others in settings profile NAME can be
    resumed.`, then `<id>: <reason>` for each;
  - `aw conversations were kept without hook state. These hooks start fresh on
    resume: gate, …`;
  - for each kept session of the run, `To resume this conversation: awman chat
    --agent aw --settings-profile NAME --agent-session <id>`, with `--worktree PATH`
    before `--agent` when the launch chose a worktree.

  A session resumes the manifest it was started on, including a kept fork; a
  session that made a fork resumes the original, as in aw. A session whose
  manifest no longer exists is refused with `native_resume_unsupported` and
  recovery text.
- **Version.** awman applies no aw version rule. The image's aw version is the
  user's through `.awman/Dockerfile.aw`.
- **Reserved name.** A custom agent definition named `aw` is shadowed by the
  built-in; discovery warns and names the file to rename. awman does not edit it.

### Squad task image preparation

Directory tasks build from their task-owned workspace at
`<data home>/squad/tasks/<name>/workspace`: `Dockerfile.dev` and
`.awman/Dockerfile.<agent>` live there, and the workspace is mounted in task
containers at `/awman/context/workflow`. A custom non-Git task also mounts its
chosen directory at `/workspace`, but does not build from or write recipes to
that directory. Safe legacy recipes and local inputs are copied into the task
workspace once; later edits to the old locations are ignored. Task-owned
recipes can be edited directly, and changes take effect during the next run's
image preparation. Squad does not refresh directory-task images again during
that run's generated workflow. The task-specific tags are shared by runs with
the same task name, so another awman process preparing that task can update a
tag while a run is active.

Docker and Apple Containers reuse fresh images and rebuild stale or unlabelled
images. Missing images are built. If rebuilding an existing image fails, the
run keeps that image and records a stale-image warning. The Squad card and run
details show `building` only while an image is being built, then `running`; a
reused image does not produce a building phase. Run history marks a retained
stale image with a warning indicator and its detail explains the failure.

During a build, the dashboard card, task detail, run history and run detail
show the elapsed time since the run started and the latest image tag reported
by the daemon. The card and detail views explain that the task tab opens
when the leader starts. Clear the build information when preparation or the
run ends.

### Squad in the TUI

Squad is a **pseudo-project** in the project strip, not a tab opened from the
New Tab dialog. Ctrl-S in the New Tab dialog has no Squad meaning and no
singleton squad tab exists.

- **The entry.** The Squad entry is pinned at the bottom of the strip, below
  `+ new project`, separated from the project rows. It is always shown: with
  only Default, in the collapsed (compact) strip as an `S` square, in the
  expanded strip as lowercase `squad`, and last in the narrow-terminal picker.
  It uses the strip's colours (active cyan, selection yellow) and shows pending
  attention like a project square. It is not a named project: it has no
  repositories, configuration or editor, and Ctrl-E/Ctrl-D do nothing on it.
  Ctrl-P cycling skips it, as it skips `+ new project`; it is selected by moving
  the highlight to it and pressing Enter (or confirming with Ctrl-P), or with
  the mouse. Layer 2 projects the entry as its own kind; a frontend never
  derives it from a project id or a vector position.
- **Selecting Squad** shows Squad's tabs in the tab bar, as selecting a project
  shows that project's tabs; previous/next tab stay inside Squad and returning
  restores Squad's last tab. Squad requires the daemon. When the daemon or its
  squad feature is not running, selecting Squad asks to start it with the
  existing start confirmation; declining leaves the previous project selected.
  There is no daemon-less Squad. Bare `awman squad` starts the daemon without
  asking and opens the TUI with Squad selected.
- **The dashboard** is always Squad's first tab. Its outer label is `squad`
  and its inner label stays `dashboard` through every action. It holds the task
  grid, task detail, run history, and task editor (see "Squad task editor").
  It cannot be closed. Every close route (the close-tab key, a close
  confirmation, `ui.request`, the tab API) refuses with the same Layer 2
  reason, "The Squad dashboard cannot be closed.", and changes nothing. The
  dashboard has no attach action, in the grid or the task detail, and no hint
  for one: a running task is reached by switching to its tab.
  The edit action supplies the selected task's immutable ID to the existing
  edit command. `squad edit` accepts a task name or full task ID. A removed
  task ID fails before the editor opens, even if its name has been reused.
- **Dashboard selection.** Shade the selected card's body and use a thick
  left edge on its solid rounded outline. Keep the `➡` before the task name.
  Other cards have dashed outlines and the default background. Moving the
  selection preserves each card's status colour, dimensions and body text layout.
- **Ctrl-T while Squad is selected** starts a new Squad task through the same
  catalogue action as the dashboard's `n` key
  (`FrontendAction::NewSquadTask`); it never opens a directory-bound tab. It
  opens the task editor.
- **Task tabs.** Every running task run has its own tab after the dashboard,
  titled with the task name. The tab opens when the run's leader starts,
  without user action and without moving focus, including while another
  project is selected or no TUI is running. A TUI that starts later shows the
  dashboard and one background tab per running run with its current workflow
  state, window layout and terminal history, as if it had been open throughout.
  A task tab is an ordinary workflow tab: the same windows, launch labels, OSC
  statuses and colours, workflow overview, countdown dialogs, Workflow Control
  Board, keys and close flow as an `exec workflow` tab in the same state, and
  no Squad-only key, status or control. The only behavioural difference is the
  leader's trigger verdict: when the leader decides the task is not due, the
  run ends in that tab with the verdict and the leader's reason shown.
- **Runs never wait for a person.** Every question a run can raise is answered
  from what the task captured when it was created or from the fixed unattended
  policy, immediately, whether or not a TUI shows the tab. The tab still offers
  the normal controls; a control a person opens (Ctrl-W) is theirs to answer,
  and an unanswered one is dismissed as Esc would after a bounded time so the
  run continues.
- **When a run ends** (completed, failed, cancelled or not triggered) its tab
  shows the final state and closes by itself after a 30 second grace period,
  shown as a countdown in the style of the yolo countdown. Esc hides the
  countdown in that TUI only; it does not keep the tab. The next run of the
  same task opens a new tab; a tab never moves to a later run.
- **Closing a running task's tab** follows the `exec workflow` close flow, with
  the same confirmation, and stops that run's workflow. It closes in every TUI.
- **Several TUIs.** Squad is one shared set of tabs held by the daemon. Every
  TUI attached to that daemon, including a TUI whose own projects run on the
  builtin backend, shows the same dashboard, tabs, workflow state and terminal
  content, and stays in step without a refresh. An action taken in one TUI
  (a dialog answer, a board choice, a countdown dismissal, closing a tab)
  takes effect exactly once and is reflected in all of them; a second,
  competing action is refused or ignored visibly, never applied twice. Any TUI
  can type into and resize a task terminal by taking control of it through the
  terminal grant; one TUI holds it at a time and the others see who does.
  Focus and the selected project stay per TUI.
- **Daemon loss.** When the daemon stops or the connection is lost, Squad's
  tabs are shown as disconnected, never as live, with a notice that says so;
  the TUI reconnects in the background and restores current state. The user's
  other projects are unaffected.

### Squad task editor

Creating and editing a Squad task in the TUI use one sectioned editor in the
dashboard tab. It opens from the dashboard's `n` (new) and `e` (edit) keys, `e`
in the task detail, Ctrl-T while Squad is selected, and `squad add
--interview` / `squad edit <task> --interview` typed in a TUI command box. All
of them go through `FrontendAction::NewSquadTask` / `EditSquadTask`. The CLI
keeps its sequential `--interview` and its scripted flags.

- **Navigation.** An overview lists the sections; Enter opens one, Esc backs
  out one level (input, then section, then overview, then close). Sections can
  be opened in any order and revisited; no field forces another. The sections
  are task details (name, description, interval), workspace (workspace and
  mount scope), leader and agent pool, overlays, prerequisite policy, and
  review and save.
- **New task overview.** Show missing required inputs beside Task details as
  the draft changes, before review. Mark sections the user can leave alone as
  optional and flag pending workspace confirmations. Review still validates
  the draft before offering Save.
- **One draft.** The editor keeps one complete draft across sections,
  previews, refusals and terminal resizes. Nothing is saved until Save in the
  review. Leaving with unsaved changes asks whether to discard them or keep
  editing.
- **Rows and inspector.** A section is a list of fixed-height rows with a
  separate inspector that shows the selected row's full value (long
  descriptions, paths, list entries), its help and its problems. The list keeps
  its selection and scroll position; ↑/↓, PageUp/PageDown and Home/End move in
  it. On a narrow or short terminal the same content is shown as one scrolling
  screen with the input on its own row. The description is edited as multiline
  text; other inputs are single-line with the usual editing keys.
- **Inherited and own values.** The leader agent, leader model and agent pool
  show the task's own value separately from the value that applies without
  one, and where that comes from. Each can be kept, set, or cleared back to the
  inherited value. The pool is either inherited whole or the task's own list.
  Overlays are an ordered list that can be added to, edited, removed from and
  reordered; overlays the daemon adds to every run are listed read-only.
  Changing one field never writes the others.
- **Fields fixed at creation.** On an existing task, name, workspace and mount
  scope are shown read-only with the reason: they are captured once and define
  the task's identity and isolation. A new task chooses the default task
  workspace or a custom folder or repository, and the mount scope for a custom
  repository root. A custom workspace that is a parent of the current
  directory, or that is not a repository root, needs an explicit confirmation
  in the editor before the task can be saved; changing the path asks again.
- **Prerequisites.** The section shows the stored decisions and offers to
  decide them through the workflow prerequisite questions. Esc during a
  draft's questions returns to the editor and keeps its previous policy. A
  new task whose prerequisites were never decided is saved with none, and
  unattended runs then deny credentials.
- **Review and save.** The review shows Layer 2's validation of the whole
  draft: problems by field, every pending change, and for a new task the
  workspace and scope that will be captured. Save is offered only for a changed
  draft that validated. It commits the task and its agent pool together or not
  at all.
- **Refusals.** Invalid input, a refused save and a daemon or connection
  failure keep the draft and say what to fix. If the TUI's primary engine
  fails while an editor has unsaved changes, the fatal acknowledgement waits
  until the editor is closed. If the task's definition changed
  elsewhere, nothing is overwritten: the editor loads the latest version, keeps
  the draft, and offers Save again only after the user reviews the draft
  against it. If the task was removed, the editor says so and never recreates
  it. Pausing, resuming, triggering or running the task is not a conflict.
- **Uncertain saves.** When the answer to a save is lost, the editor reports
  the result as unknown, not as saved, checks what the daemon recorded, and
  then shows either the saved task or the kept draft. While the command can
  reconcile the save, the draft is locked until the outcome is known. If a
  create command itself ends with an unknown save outcome, the draft remains
  readable and cannot be submitted through a new conversation that lacks
  the original save receipt. The user can check the dashboard before
  starting another task.
- **Running tasks.** Saving changes what later evaluations and runs use. A run
  in progress, its tab and its terminals are not changed.

### Attaching to a running workflow

`attach <terminal | command | task>` is the one way to view running work that
does not already have a tab in this TUI; a Squad task is only one way to name
it. `squad attach <task>` is an alias that resolves the task's current run and
delegates. Existing flags, aliases and selector rules are kept: `--step`,
`--read-only`, repeatable `--annotation`, and `--container` (a recorded
container name or an unambiguous prefix).

- **Targets.** A terminal target attaches to that terminal only. A command or
  task target follows the pinned run: its leader, the handoff to workflow
  steps, parallel steps, setup and teardown, until that run ends. It never
  moves to a later run of the same task. An explicit step, container or
  terminal selector focuses that target within the pinned run and never picks
  another run.
- **Reach.** Any running workflow whose execution owner the caller can reach
  and is authorized for can be attached, whichever frontend launched it.
  A workflow whose owner cannot be reached (for example one running inside a
  builtin-backend TUI process) or for which the caller lacks authority fails
  with an explicit reason. Attach never discovers runtime containers itself.
- **Parity.** A workflow viewer shows what the producing tab shows, from the
  producer's published launch facts and reported status: container windows,
  labels, colours, stuck indicators, the workflow overview, the live countdown
  and any pending decision, immediately on attach. It never restarts a timer,
  replays an answered prompt or infers state from silence; unknown or stale
  information is shown as such.
- **Authority.** Viewing, workflow control and terminal input are separate.
  Terminal input and resize need the terminal grant. Board choices, countdown
  dismissal, dialog answers, cancel and tab close need workflow control
  authority, which the owner grants to the local owner's frontends and never
  to a `--read-only` viewer. A read-only viewer can inspect the workflow state
  and the board but cannot type, resize, dismiss a producer countdown or
  change the run. A request without authority, for a replaced launch or with
  a stale dialog revision is refused with a visible reason.
- **Waiting.** A confirmed running run without a matching terminal waits up to
  ten seconds with “Waiting for agent terminal to start…”. Idle or unknown
  targets, invalid selectors and transport failures fail directly.
  Cancellation, run completion or replacement and timeout are explicit
  outcomes. CLI and TUI consume this Layer 2 decision.

### Detach and abort

Detach and abort/cancel are different actions with different labels.

- **Detach** ends only the local viewer: its subscriptions and grants are
  released, the run and its agents keep running, the previous view is
  restored, and attaching again works at once. In every attach viewer Ctrl-\\
  and Ctrl-C detach, in every phase: startup, leader, agent steps, between
  steps, setup and teardown, and completion; with terminal focus, a parallel
  slot focused, windows minimized, or a countdown or Workflow Control Board
  open. The viewer handles these keys before any terminal or dialog handler.
  A detach key never writes a byte to the agent and never submits an abort.
  Closing the viewer or losing its connection also only detaches. The viewer's
  hint reads `Ctrl-\ detach (run keeps going)`.
- **Abort/cancel** is the workflow's own control (the board's `abort`, the
  command's cancel), requires workflow control authority, stops only the
  targeted run or step, and follows the normal workflow stop and cleanup
  policy. Esc on a countdown and the board's choices keep their meanings.
- A Squad task tab is not a viewer: it is the run's tab. Ctrl-C and the
  close-tab key there mean what they mean in an `exec workflow` tab, and
  closing it stops the run.

### Squad run history

Opening a run in Squad history shows its saved workflow steps, setup and teardown
phases, dependencies, and recorded outcomes in the run-detail modal. Up/Down and
Page Up/Page Down scroll the detail; Left/Right pan a wide workflow. Runs without
a workflow say so. If the run's saved state was removed or cannot be read or
understood, the detail reports that it is unavailable while keeping the run's
reason and error visible.
