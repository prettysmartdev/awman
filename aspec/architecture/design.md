# Project Architecture

## Overview

awman follows a **four-layer architecture** that separates data, business logic, command dispatch, and presentation. This design ensures functional parity across its frontend adapters (CLI, TUI, API) while maintaining code health and enabling future frontend implementations.

Pattern: one executable with application/runtime dependencies statically linked
or embedded; only the platform system ABI may remain dynamic, as specified in
[`aspec/foundation.md`](../foundation.md) and checked by the release pipeline.

For the complete architectural specification, see [`aspec/architecture/2026-grand-architecture.md`](./2026-grand-architecture.md).

## Design Principles

### Principle 1: Simplicity over Conciseness
Intermediate developers should feel at home in this codebase. Code is optimized for readability and maintainability, not brevity.

### Principle 2: Layered Testing
Unit tests, integration tests, and end-to-end tests are combined to achieve maximal coverage while keeping tests focused on their layer's concerns.

### Principle 3: Layered Architecture
Strict unidirectional dependencies between layers prevent cross-cutting concerns and ensure that lower layers never depend on higher layers.

### Agent version ownership

Users select agent binary versions through agent Dockerfiles and installation templates. Agent definitions, readiness checks and launch admission must never require an exact binary version or reject an upgrade for differing from a bundled default. The sole version distinction is OpenCode 1.x versus 2.x, whose breaking interfaces have separate adapters; those adapters check only the major inside the image. Other agents have no version admission policy. This includes `aw`, whose definition sets `cli_version = None`. Bundled artifact choices are installation defaults, not compatibility requirements.

## Four-Layer Architecture

```
┌─────────────────────────────────────┐
│  Layer 4: Binary                    │ src/main.rs
│  (Entry point only)                 │
├─────────────────────────────────────┤
│  Layer 3: Frontends                 │ src/frontend/{cli,tui,api}
│  (Presentation + Input, no logic)   │
├─────────────────────────────────────┤
│  Layer 2: Command                   │ src/command/
│  (Business logic, command dispatch) │
├─────────────────────────────────────┤
│  Layer 1: Engine                    │ src/engine/
│  (Runtime primitives)               │
├─────────────────────────────────────┤
│  Layer 0: Data                      │ src/data/
│  (Types, config, persistence)       │
└─────────────────────────────────────┘
```

### Layer 0: Data (`src/data/`)
- Configuration (global, project and repo config)
- Project identity, bindings, store, pins and the resolved project workspace (`src/data/project/`)
- Session and workflow state
- File I/O and database access
- Environment variable handling
- On-disk data contracts (JSON schemas, SQLite migrations, and the in-place upgrade of the builtin runtime's SQLite catalog: allowlisted protocol versions only, backed up to `db.pre-<protocol>` with a manifest first, restored through the `awman-catalog-restore` journal, committed by rewriting the state directory's runtime marker last)

**Constraint**: Imports only from `std`, third-party crates, and `crate::data::*`

### Repository checkout naming

`data::checkout_paths` owns generated Git branch names, worktree folder names,
repository keys and checkout path construction. It exposes **one** generation
entry point, `generate_checkout_name(&NamingRequest)`, which returns a validated
branch candidate and a portable worktree folder name (the *leaf*) together.
Commands choose the purpose and supply already-resolved metadata and the pinned
naming policy; engines validate against Git and the filesystem and allocate
exclusively. No other layer assembles a prefix, separator, suffix or slug for a
branch or worktree, and Layer 0 never imports command types. Domain layout types
(API, squad, worker and skill-library paths) delegate their checkout locations
to this module. awman is beta software and does not guarantee naming or path
compatibility across versions.

**Readable names.** A generated name is `<prefix><prefix separator><body>`; an
empty prefix means neither prefix nor prefix separator. The body is built only
from human metadata, joined by the part separator:

| Purpose | Body, in order of preference |
|---|---|
| Work item (Linear, GitHub, local, HTTP, worker item) | public identifier + lowercase title words; title words alone; identifier alone; `work-item` |
| Workflow without a work item | workflow file stem; `workflow` |
| Synthesized pull-request branch (fork or deleted head) | `pr`, the number, then title words when known |
| Auxiliary project session checkout | the selected branch or pull request as a label; `session` |
| Worker run moved into the user's repository | as a work item; else the task or workflow label; `work-item` |

- The public identifier is what a person calls the item: `ENG-123` for Linear,
  the issue number for GitHub, the four-digit number for a local work item, and
  a provider's human identifier when it has one. Its case and inner punctuation
  are preserved; the part separator joins it to the title words and separates
  those words. With the defaults, `ENV-123` "Some issue name" is
  `awman/ENV-123-some-issue-name`.
- Opaque provider IDs, URL tokens, UUIDs, run IDs, stable work-item keys and
  hashes are never name components and never a fallback. The workflow name,
  provider name and project identity (label, directory name, ID) are never added
  to a name that a work item already identifies. A project's bound repositories
  all receive the same body, and renaming the project changes nothing.
- Title words are lowercase ASCII letters and digits; everything else separates
  words. Title material is truncated at a word boundary before the identifier is
  touched, and room is reserved for a collision suffix. Empty or all-punctuation
  metadata falls through to the next row entry. No model call or extra provider
  request is made to invent a name.
- The worktree leaf has the same components and policy, encoded as one portable
  directory component: a `/` in the branch becomes the part separator, never a
  nested directory. The leaf is joined beneath the existing repository-key
  parent `~/.awman/worktrees/<dirname>-<hash8>/`. The readable-name rule applies
  to the leaf only; the parent keeps its internal hash and is never renamed,
  slugified or hidden to satisfy it.
- Generated branches pass the production Git branch validator; generated leaves
  are bounded, never begin with `.` or `-`, never end with `.` or `.lock`, and
  are never a reserved device name.

**Policy.** `worktree.naming.prefix` (default `awman`),
`worktree.naming.prefixSeparator` (default `/`; one of `/`, `.`, `-`, `_`) and
`worktree.naming.partSeparator` (default `-`; one of `-`, `_`, `.`) are ordinary
scalar settings, resolved leaf by leaf through
[Configuration precedence](#configuration-precedence). Prefix `connor` with
`.` and `-` gives `connor.ENG-123-some-issue-name`; with `/` and `_` it gives
`connor/ENG-123_some_issue_name`. The prefix and its separator are separate
values: a prefix that already ends in a separator is refused with the key and
the supplying layer, never repaired. An explicit empty prefix differs from an
unset one, which inherits. The policy is validated before any allocation or
launch and is pinned for the invocation: every bound repository uses it, and a
later configuration change does not affect an admitted run. There are no
templates, substitutions or provider-specific formats.

**What is generated and what is preserved.** The policy applies to every branch
awman generates: workflow and work-item branches, synthesized pull-request
branches, auxiliary project branches and rehomed worker branches. Explicitly
requested branches, same-repository pull-request head branches, a workflow's
`checkout_create_branch` value, explicit `into` paths and existing worktree
paths keep their spelling and are validated by their existing entry points; the
worktree leaf for an explicit branch is still generated. Commands that create no
branch today do not start creating one.

**Collisions and allocation.** Equal readable names are never evidence of equal
ownership. One Layer 1 operation checks a candidate against local branch refs
(including directory/file conflicts such as `a` against `a/b`), worktree
registrations and the destination path, treating names that differ only in case
as the same name on every platform. A failed query is an error, never
"available". A taken name yields the next free numeric ordinal, starting at 2,
appended to the original semantic base with the part separator (`-2`, `-3`, …).
For several repositories the suggestion uses one ordinal free in all of them.
Probing reserves nothing: creation is exclusive (it never attaches to, resets or
overwrites an existing branch or directory) and is serialized per repository
across awman processes. A collision is never permission to reuse.

- *Interactive runs* show the conflict as a warning with the free suffixed name
  already in the field, and let the user edit it (see
  [Workflow prerequisite lifecycle](#workflow-prerequisite-lifecycle)). A name
  the user accepted is never silently replaced: a conflict found at creation
  returns to the same review with the draft intact.
- *Unattended runs* (headless CLI, API, queue, squad, worker) take the base or
  the next free ordinal without asking, report the chosen branch and path, and
  retry only proven collision races within a fixed bound. Exhaustion and every
  other Git or I/O error fail with the name and the reason.

**Identity and records.** Names are not identity. Stable source IDs, work-item
keys, run IDs, project and binding IDs stay in private state: workflow state
keys, the repository-key parent, lease directories and private refs such as
`refs/awman/pull-heads/…`. Each allocation is recorded privately under
`<data home>/worktree-allocations/` (owner identity, repository, actual branch,
actual path, how each value was chosen and the policy it was generated with).
Retry, resume, recreation, publication, merge-back and cleanup read the recorded
branch and path; they never recompute a name from current metadata or
configuration and never infer ownership from a prefix. A title edit, Linear team
move, project rename or configuration change therefore cannot redirect an
admitted run. A different owner with the same readable inputs collides and gets
its own name.

**No legacy compatibility.** There are no legacy naming generators, compatibility
exports, historical path searches, state migrations or automatic adoption of
names produced by earlier versions (`awman/work-item-NNNN`, `NNNN/`,
`awman/workflow-<name>`, `wf-<name>/`, `br-<branch>`, `pr-<N>`, `pr/<N>`,
hash-suffixed components, provider-slug-and-key names, project-prefixed names
and run-ID names). Existing branches and worktrees are neither renamed nor
deleted; they are reachable only through the explicit session selectors
(`--branch`, `--worktree`) with their normal ownership validation. Saved
workflow state that the current lifecycle cannot place fails clearly and points
to those selectors.

**Other checkout locations.**

- Remote sessions and workflow clone steps derive their default directory from
  the same URL/SCP/local-path leaf policy, stripping `.git` and encoding unsafe
  names. Workflow clones pass that directory explicitly to Git, including when
  transport credentials change the URL used for cloning.
  The obsolete per-session `repo/` and `worktree/` checkout slots are removed;
  API session initialization does not create placeholder checkout directories.
- Lease clones retain `<workRoot>/leases/<lease_id>/`: a private lease lifetime,
  not a user-facing worktree. Squad workspaces and skill-library clones retain
  their task/library namespaces. These lifetimes are distinct from reusable
  repository-keyed worktrees and are outside the naming policy. A lease's work
  rehomed into the user's repository is a generated checkout and follows it.

### Agent image references

`data::image_tags` owns every image reference awman derives, and one function,
`agent_image_component(agent)`, owns the part of a reference that names the
agent. Build, inspection, freshness, launch, workflow and squad pools, `ready`
and lease provisioning all obtain agent references from this module (directly
or through `Session::agent_image_tag`); no other code formats, parses or
sanitizes an agent name into a reference.

- **Exact form.** A name that is already a valid OCI repository-name component
  (`[a-z0-9]+((\.|_|__|-+)[a-z0-9]+)*`), has no `.` and is at most 64
  characters is used unchanged. Every built-in name and every ordinary custom
  name (`pi`, `opencode-v2`, `my_agent`, `a--b`) is exact, so its references
  are the ones earlier versions produced.
- **Hashed form.** Any other name (a trailing separator such as `pi-` or `pi_`,
  a mixed separator run such as `a-_b`, three or more underscores, uppercase or
  other characters, a `.`, or more than 64 characters) is
  `<stem>.<hash>`: `<hash>` is the first 12 hex digits of the SHA-256 of the
  original name's UTF-8 bytes, and `<stem>` is the sanitized name cut to 51
  characters with trailing separators removed (`agent` when nothing is left).
  The component is never longer than 64 characters. A custom agent name cannot
  contain `.`, so a hashed component can never equal an exact one, and two
  names that sanitize to the same stem differ in their hash.
- **References.** `awman-<repository stem>-<component>:latest` for a
  repository setup root, `awman-project-<dir name>-<id prefix>-<component>:latest`
  for project-owned setup, and `awman-<repo key>-<inputs hash>-<component>:latest`
  for a lease. The lease form uses the same component (it no longer truncates
  at 32 characters), so a leased image and a local image name an agent the
  same way.
- **Stale images.** A hashed component contains a `.`, which no earlier version
  put in an agent component, so a name that needed hashing never reuses an
  image built under an earlier, ambiguous reference. An exact name keeps its
  reference; an image left there by a different agent under an earlier version
  carries another `dev.awman.inputs` label (a custom recipe names its
  definition) and is rebuilt by the normal freshness check before it is used.
  awman does not delete or rename images under earlier references; they are
  removed with the runtime's own image command, and `awman ready --build`
  rebuilds under the current reference.

### Layer 1: Engine (`src/engine/`)
- Container-class runtime backends (Docker, Apple containers, builtin microVM)
- Workflow execution engine
- Git operations (init, worktree, merge)
- Overlay management (mounts, env vars, auth)
- Authentication and TLS
- Squad scheduling, OCI acquisition, ACP transport, and credential refresh; the complete current module list is in the grand architecture’s Layer 1 section.

**Constraint**: Imports from Layer 0 + `crate::engine::*` only

### Layer 2: Command (`src/command/`)
- Command dispatch and routing through the catalogue-driven build table
- `Startup` orders initialization, `Engines` assembles engine handles, and `HeadlessDefaults` supplies unattended answer profiles.
- Business logic for each command (`init`, `ready`, `exec`, `chat`, etc.)
- Workflow step execution coordination
- Error handling and user messaging

**Constraint**: Imports from Layers 0–1 + `crate::command::*` only

**Core messages** (Layers 0–2: errors, warnings, hints, help text):
- Name a fix as a full CLI command, e.g. `` run `awman ready --build` ``. A
  command works from a shell whichever interface the user is in.
- Never name interface-specific UI: TUI tabs, keys or screens; editor sections
  such as Project settings.
- A frontend that has its own way to do the fix appends that step itself,
  keyed by the error's stable code or type (for example
  `src/frontend/tui/project_remediation.rs`). It does not repeat a command the
  core message already names. The CLI's own table
  (`src/frontend/cli/mod.rs`, `cli_hint`) is keyed by code only, so a command
  relayed from the daemon, which carries just its code and message, prints
  the same text as one run in-process.
- Error classification lives on the error: `exit_code`, `stage`, `code` and
  `http_status` are methods of `CommandError` (and `exit_code` of
  `EngineError` and `DataError`), with exhaustive matches. The API derives a
  command failure's code and HTTP status from `CommandError::code` and
  `CommandError::http_status` alone (`ApiError::from_command_error`), for
  every admission stage (session creation, argument validation, command
  admission) and queued results alike; malformed input with no more specific
  variant is `CommandError::InvalidRequest`, never `Other`. A stored
  automation command's exit code has one rule too
  (`automation::launch::automation_exit_code`): the provider's nonzero exit
  first, then a cancellation (130), and a failed automation is never 0 — for
  a foreground run's profile completion (which reads the exit the run's
  finish left) and for the daemon's crash recovery (exit unknown) alike. A
  cancelled queued command follows the one session rule
  (`session::session_exit_code_of`): an agent's own nonzero exit is kept,
  anything else is 130, with `outcome: cancelled` and `failure.code:
  cancelled`; a command cancelled before it ran is seeded as `Aborted`.
  Project failures carry a typed
  `ProjectErrorCode` (`src/data/project/error_code.rs`), whose wire spelling
  and HTTP status are decided there once.

### Layer 3: Frontend (`src/frontend/`)
- CLI (clap-based command-line interface)
- TUI (Ratatui-based terminal UI)
- API (HTTP API server)
- Squad has no frontend adapter of its own (WI 0180): its runs are presented through the instance frontend path every tab uses, and its dashboard is part of the TUI. See "Squad tab set, shared run path and attachment".

**Constraint**: Frontends are presentation-only. All business logic lives in Layer 2. Frontends communicate with lower layers via traits that delegate user input and receive outcomes for display.

**Frontends must NOT**:
- Implement agent selection or default logic
- Compute workflow step options (a Workflow Control Board request carries
  its choices with labels, availability and reasons; frontends add only
  keys, glyphs and layout)
- Validate unsupplied flags
- Answer a typed dialog with a character: the mount-scope question carries
  its `Prompt<D>` and is answered with its decision
- Hold a key, label or dismissal answer of their own: every keyed question
  is a Layer 2 `command::prompts` constructor, rendered by the instance
  frontend's `pick_from_keyed_prompt` (TUI, relayed CLI) or the CLI's
  `pick_from_prompt`, which both decode the key through the prompt, and
  every text question a `TextPrompt` asked through `ask_text_prompt`. What
  Esc is called comes from `prompts::dismiss_label` (the dismissal
  answer's label, or `prompts::ABORT_LABEL` when dismissing aborts), so
  `Custom` and `Review` requests always carry a `dismiss_label`. A question
  is never a numbered list with a default row: a list of data rows
  (`ListPicker`, e.g. the queue's work items) has no default, and a relayed
  CLI asks again on a typo and treats an empty line as the dismissal. A
  multi-question exchange (`ready`'s image-source setup) is sequenced once in
  Layer 2 (`commands::ready::source_questions`) over each frontend's
  renderers. Dismissing never writes: a dismissed question gives the
  prompt's non-writing answer (init's Dockerfile question: `Skip`)

**Interrupts.** Process signals belong to Layer 3; Layers 0–2 never read
them. A frontend hands a command the invocation's cancellation token
(`Dispatch::with_cancellation`), and the command observes it: an agent
launch stops and removes its agent, a relayed CLI run forwards one `Cancel`
to the daemon, a remote `--follow` or setup wait stops locally (the server
job keeps running) and `daemon logs --follow` ends. The CLI's Ctrl-C has two
stages (`src/frontend/cli/interrupt.rs`), read by a listener task of its own
so they advance while the command blocks: the first cancels the token and
the CLI waits for the command; the second exits 130 unless the command
claimed it (`CliInterrupt::claim_force`) to finish its own forced stop, as
the foreground daemon does (`DaemonStop { drain, force }`: drain, then
`StopMode::Now`); any later one exits. CLI prompts on a terminal read keys
in raw mode with the same token in scope (`InputInterruptGuard`), so Ctrl-C
at a prompt is the first stage and the question is aborted
(`CommandError::Aborted`, exit 130), never answered with its default. Every
CLI prompt, picker, secret, countdown key and relayed question reads keys
through one source (`per_command::helpers`), so Ctrl-C means the same
everywhere; Esc is the prompt's dismissal answer and Ctrl-D the end of input.
A command that waits on its own (`attach`, `agents --watch`) ends on a child of
the same token and reads no SIGINT of its own; it may still read SIGTERM and
SIGHUP. An instance dialog answered `Interrupted` (a relayed Ctrl-C, or
Ctrl-C at any TUI command dialog — Esc is that dialog's dismissal) is
`Aborted` too (`InstanceCommandFrontend::ask_dialog`). A question asked from
async command code that blocks on the person's input
is asked off the executor (`spawn_blocking`), as is blocking file I/O on a
launch path (`launch::off_executor`). The daemon itself reads
only SIGTERM, from a service manager.

### Layer 4: Binary (`src/main.rs`)
- Single entry point
- Sets up chosen frontend (CLI, TUI, API, or squad)
- Delegates to frontend for all functionality

## High-level Data Flow

```
User Input
    ↓
Frontend (Layer 3) receives input
    ↓
Frontend calls Dispatch::run_command() (Layer 2)
    ↓
Command business logic executes (Layer 2)
    ↓
Command delegates to Engine (Layer 1)
    ↓
Engine reads/writes Data (Layer 0)
    ↓
Frontend receives Outcome
    ↓
Frontend renders output
    ↓
Output to user
```

## Execution Isolation

All agent code execution occurs inside an isolated container or microVM managed by the `ContainerRuntime` (Layer 1). The host is never directly exposed to untrusted code. The builtin backend uses a Linux microVM; selecting it does not run agent code on the host. It is selected with `runtime.kind: "builtin"` and released experimentally for macOS on Apple Silicon and Linux x86_64 GNU with KVM (`RELEASED_TARGETS` in `engine::container::builtin`). Linux ARM64 remains gated on separate native acceptance. Linux x86_64 uses private-memory boot so the process-owned kernel callback allocation cannot become shared writable guest RAM.

- **Mount scope validation**: Git root, current working directory, or abort. A named project mounts
  each of its individually authorized repository roots; a parent directory is never mounted to
  cover several of them (see [Projects](#projects-wi-0045) and [`security.md`](./security.md)).
- **Auth isolation**: API keys stored in secure hashing, env vars injected at container startup only
- **TLS enforcement**: Self-signed certificates with stable fingerprints

The builtin VM worker is the same awman executable re-executed with a private
internal worker-mode descriptor. The binary routes that reserved mode before
normal frontend, Tokio, and TUI startup; normal invocations continue through
the standard binary-to-frontend path. The worker takes over its process for the
VM lifetime. It is not hosted in the main process or a thread, and it is not a
separately extracted helper executable. Kernel and guest-agent payloads are
compiled into the executable; writable disks, image caches, databases, sockets,
and logs remain runtime state on disk.

### Runtime backend operations

Claude argv prompts follow an explicit `--` end-of-options marker, so variadic
options such as `--add-dir` cannot consume the task as another directory.
Stdin prompt delivery is unchanged.

Container-tier agent launches keep initial prompts of at most 64 KiB in their
normal delivery channel. Larger prompts that would be argv operands are staged
verbatim in a private temporary file, mounted read-only, and replaced with a
short instruction to read and follow the entire file as the user's task. This
applies equally to interactive and argv-based headless agents on Docker, Apple
and builtin; stdin and ACP delivery stay unchanged. Prompt mounts follow the
existing confirmed-exit lifetime guards, including failed launches and retries.
No prompt content is truncated, shell-expanded or promoted to a system prompt.

The engine owns a backend contract expressed as operations, not as a required
CLI binary. It selects a backend, checks availability, creates/attaches/stops
agent instances, streams execution, lists and removes agents, inspects/removes
images, and either builds or imports images according to backend capabilities.
Docker and Apple container backends implement these operations through their
host CLIs. The builtin backend (a container-tier driver: tiers follow capability
shape — OCI images, ephemeral lifecycle, host mounts — not isolation
technology) implements them through the embedded SDK and
microVM worker; it has no host runtime CLI, and operations that do not apply
are reported as unsupported. Command orchestration chooses operations from
backend capabilities (including build or import image acquisition), and
frontends render shared outcomes. Docker-shaped argv is private to the CLI
backends and is not the general runtime contract.

### Cleanup plan and inventories

`awman clean` is one command with one flow: discover, show, confirm, delete.
Its safety rules are in `security.md` ("Cleanup safety") and its user contract
in `aspec/uxui/cli.md` ("Cleanup (`clean`)"). The layers divide the work:

- **Layer 0, `data::cleanup`** holds plain records and no decisions about a
  runtime.
  - *Plan.* A `CleanupCandidate` names its `CleanupCategory`, its
    `CleanupStore` (a runtime family or the data home, with the endpoint or
    state root that tells two apart), a `ResourceIdentity` (an immutable
    runtime id, a store record with its revision, or a path confined to an
    owned root with the node identities seen at review), a `ByteEstimate`, a
    `Disposition` (eligible, retained with a `Retention` reason, or
    unavailable) and the `SafetyFacts` removal must re-establish. A candidate
    whose ownership rests on a name alone, or whose category is unknown, can
    not be constructed as eligible.
  - *Sizes.* An estimate is exact, estimated or unknown, with separate
    logical and reclaimable figures and an optional dedup key. `ByteTotals`
    counts storage sharing a key in one store once, never adds logical to
    reclaimable, and counts unknown sizes instead of treating them as zero.
  - *Outcome.* A `CleanupReport` is the preview and later the result of the
    same entries: eligible, retained, unavailable, failed, already absent or
    deleted, with deleted/retained/skipped/failed totals. An entry is
    credited once. The report is an additive field of the existing `clean`
    outcome; every record tolerates fields and kinds added later.
  - *Reference roots.* `ReferenceRoots` is the read-only inventory of
    everything that keeps an object alive, assembled from one reader per
    source: registered projects, workflow runs, worktrees, squad tasks,
    worker leases, sessions, image preparations, API session state and
    context pins. A source is complete or unknown; a reader that fails, is
    interrupted or was never run leaves its source unknown. An object is
    unreferenced only when every source that could refer to its kind is
    complete and none does. Images match by tag, image id and digest alike,
    and an owner may keep a whole name family alive. `ProtectedImages` is
    the enabled-builder source root set and fails closed in the same way.
  - *Confined removal.* `data::cleanup::confined` inspects and removes one
    reviewed path beneath an owned root through directory descriptors,
    without following links, rechecking the root's and the candidate's
    identity at the mutation boundary. On platforms without that primitive
    (currently Windows), filesystem candidates are retained as unsupported
    in both the plan and the removal result; path-based deletion is not a fallback.
- **Layer 1, `engine::cleanup`** holds the mechanics, one `CleanupSource`
  per store (builtin, Docker, Apple Containers, and the data-home sources for
  worktrees, workflow context and API session data). A source offers a
  bounded, cancellable, read-only `inventory` and a `remove_by_identity` that
  takes the producer's exclusion, finds the object by identity, compares it
  with the reviewed facts, rechecks liveness and removes exactly that
  object. Both run off the async executor. This is a small fixed set, not a
  plugin framework, and it has no source for the retired `sbx` runtime.
  The saved Squad environment's source lives beside its storage owner in
  `engine::squad::env_store::cleanup` and implements the same `CleanupSource`.
- **Layer 2 startup** for one-shot cleanup binds the selected identity without
  initializing the builtin backend, upgrading its state or reconciling
  project leases. The individual inventories report unavailable runtimes.
- **Layer 2, `CleanCommand`** resolves the data home, the builtin `stateDir`
  and the runtime handles, collects the reference roots, runs every
  inventory whatever `runtime.kind` selects, merges the result into one plan,
  owns the confirmation and `--yes`/`--dry-run`/`--squad-env`, collects fresh
  reference roots before each removal, and removes eligible candidates in
  stage order: stopped objects, images, registrations, layers, caches, files,
  keychain. It holds no store or runtime lock while the user is asked.
- **Layer 3** renders the plan and results and deletes nothing itself.

The exclusion per category is the producer's own: the runtime's atomic
remove-by-id for runtime objects; the image build lock and lease-image lock
for lease images; the builtin import lock, catalogue lock and exclusive image
lease for builtin registrations and layers; the OCI cache lock and the
archive's lease for cached archives; the checkout allocation lock for
worktrees and the workflow context lease for run context and saved state.
The shared database records confirmed session purges and guards API session
removal. Migration backups use the database migration lock. Squad writers
and cleanup in the same data home serialize keychain changes and cleanup
compares the reviewed revision under that lock. Apple objects without an
atomic identity-based removal operation remain inventory-only.

### Builtin backend capabilities and image sources

The builtin backend imports Linux OCI images and executes cached images. Its
normal acquisition sources are an explicitly selected OCI registry, Docker
Engine image store, Apple Containers store, or archive. A source is typed and
explicit, so a registry reference cannot resolve against a same-named daemon
image. Image identity records reference, platform, content digests, and source
kind. With `runtime.builtin.builder.enabled`, a command whose `BuildPolicy` allows it
may build through the local Docker Engine (Unix socket) or Apple Containers
store selected by that image's resolved source, then import from that same
source. `ready` (`Ready`), API session setup, and the agent availability check behind
`chat`/`exec prompt` may build. Project-owned `ready --refresh`, `init` audits and
`project setup` use this same preparer for bootstrap and post-audit images,
including `project setup --build` without an audit. They never call the importing
runtime's direct build operation.
Only agent images are imported; the base stays in the selected source store.
Bootstrap preparation must complete before the audit launches, and a successful
audit forces a new preparation pass for every trusted project agent Dockerfile,
whatever it edited. When an importing runtime cannot rebuild the default image
(no source for it, or no local builder), the one typed check
(`AgentImagePreparer::audit_rebuild_unavailable`) makes `init`, `project setup`
and `ready --refresh` warn with the same `AuditRebuildUnavailable` text instead
(`project setup` reports it as a failed rebuild).
Every setup-image pass is one engine helper
(`image_prep::setup_images::prepare_setup_images`) on either kind of runtime:
`ready`'s own images (the base and the selected agent, or with `--build` every
trusted agent Dockerfile), `init`'s audit bootstrap (the base, then the
selected agent), the post-audit passes of `init`, `ready --refresh` and
`project setup`, and `project setup --build` (the base, then the selected
agent and every other trusted agent Dockerfile). It first asks the runtime's
`availability()` on the blocking pool and fails the base with its typed reason.
Each agent's definition is resolved again (an audit may have edited setup
files) and its generated Dockerfile synchronized first. A building runtime
keeps an installed image unless the `BuildPolicy` forces a build
(`forces_build`: `ready --build`, `init`, `project setup` and every post-audit
pass) or a custom definition's recipe was rewritten; API session setup
(`SessionSetup`) also rebuilds a stale or unlabeled installed image in this
same pass (a failed rebuild keeps it and reports `image_stale`), so session
setup is one pass with no separate refresh before it. Every image is built as
a staged `ImageBuildSpec` through `AgentImagePreparer::build_if_needed`
(only a `StagedBuild` makes one: a recipe staged from the bytes it hashed,
including awman's default project template for a root without one,
`SessionImageInputs::stage_default_project`): its recipe read once through the
root's one `RecipeReader`, hashed, and
built from a private copy of exactly those bytes (an agent's pinned to the
base tag) with that hash as its inputs label, under the cross-process build
lease (an agent's build also holds the base's lease, keeping the parent it is
hashed on fixed), with the preparer's child cancel token, and verified
afterwards. The build context is validated once, by the runtime's own build
on the blocking pool. No file read, image lookup or build blocks the executor.

`image_freshness::RecipeReader` is the one reader of a root's recipes
(`Dockerfile.dev` or `runtime.dockerfile`, `.awman/Dockerfile.<agent>` and
their `.dockerignore` files): the generated-recipe preview and provisioning,
the readiness review's hashes, every refresh, every staged build and `ready
--refresh`'s customised-Dockerfile check read through it, so what is hashed is
what is built. Every root is agent-writable (a repository is mounted
read-write into its containers), so every read goes through
`DirBuildContext::open_file` (a held root, every component no-follow, reparse
points refused on Windows), regular files only, at most `MAX_RECIPE_BYTES`
(1 MiB), never opening a FIFO; anything else is
`ImageRecipeUnusable { path, source }`. A project-owned setup folder or a
worker lease's checkout (`SessionImageInputs::recipes` when `setup_root` is
set or the inputs are `confined`) follows no link. A repository follows a
link only when it resolves lexically to a path inside the canonical root
(`resolve_in_root`), which is then opened no-follow; a link or configured
path out of the root is refused. The root itself is resolved once per recipe
by `RecipeReader::context_root`: a repository's is canonicalized (a link
above the checkout, such as macOS's `/tmp`, is resolved; its ancestors are
not agent-writable), a confined root is used exactly as given and opened from
`/` with no link followed in any component. `RecipeReader::read_recipe`
returns a `Recipe`: the recipe bytes, both ignore files (`IgnorePolicies`:
the root `.dockerignore` and `<recipe>.dockerignore`), read once, and that
resolved root as `Recipe::context`. The `COPY`/`ADD` sources are hashed from
`Recipe::context` (`Recipe::build_context`) and the staged build is sent that
same directory as its context, so the hashed context is the built one, and a
repository under a linked parent hashes its copied files instead of leaving
them unreadable. awman's default project template is hashed and staged
through the same reader (`RecipeReader::default_project`), so there is one
way ignore files are read for hashing. The inputs hash
covers exactly those policy bytes (`project_inputs_with`,
`agent_inputs_hash_with`, which answer the two ignore paths from the read
bytes instead of the live tree; a recipe without local `COPY`/`ADD` sources
keeps its old hash), and staging always writes the effective policy
(recipe-specific, else root, else empty) beside the copy as
`<staged>.dockerignore`, so the builder never reads a live ignore file. That
file is a BuildKit feature, so awman builds only with BuildKit: every Docker
build command sets `DOCKER_BUILDKIT=1` over the inherited environment
(`ContainerCli::build_command`; the builtin local builder's Docker commands
likewise, and it builds through `docker buildx build`), and a Docker CLI
without buildx refuses the build as
`BuilderFailure::BuildKitUnavailable`, which names the fix; awman never
falls back to the classic builder. Apple's `container build` always builds
with BuildKit. A
downloaded recipe is fetched asynchronously, read in chunks up to the same
1 MiB bound (an oversize body is a failed download: the bundled template, else
`AgentDockerfileDownloadFailed`), and published (`AgentRecipeUnwritable` on
refusal) on the blocking pool. `AgentImagePreparer::prepare` asks whether a
tag is installed only through `installed()` on the blocking pool (a failed
lookup is `ImageUnverifiable`, never "absent"), and its stale-image warning's
expected inputs are only the inputs this request staged (reset per request;
omitted when the build failed before staging), never a re-read of the recipe.
An
importing runtime prepares each agent image through
`AgentImagePreparer::prepare`. The pass returns each agent's outcome
(prepared, failed with its typed `EngineError`, or skipped as untrusted;
an importing stage failure is `ImageStageFailed`, an image without a usable
source `ImageSourceMissing`); errors become text only in step statuses, where a
stage failure shows its own reason. Callers differ only in the progress
steps they report, the build policy and how they read the outcomes (`ready
--build` counts an untrusted or failed other agent as a required failure on
the pass's row, and its other-agent check does not decide those agents again;
the others warn and skip it). Every agent failure is kept, never only the
last. `ready` then verifies the selected agent's CLI inside its image, on the
blocking pool. `InitEngine::rebuild_setup_images` is the one entry for
`init`'s post-audit pass and `project setup --build`, so the command layer
never chooses between building and importing. `project setup --build` runs
after the audit unless a successful audit already prepared every image, in
the same Ctrl-C-cancellable run. The invocation's cancel reaches the preparer
as a child token: a cancelled invocation stops builds and imports, and a
dropped preparation never cancels the invocation.

Making one agent's image ready to run has one Layer 1 entry,
`AgentEngine::ensure_agent_image` (launches through
`ensure_available_for_session`; workflow prerequisites and squad steps
through `workflow_preflight::ensure_agent_image`, a thin caller whose build
output target maps onto `ImagePreparationSink::build_started`/`build_output`/
`build_finished`). Workflow prerequisites
(`WorkflowPreflightPlan::prepare_images`) add no image rule of their own:
after the pool's one stale refresh they call that entry for every image
check (keeping only the headless agent-setup gate, the import provenance
re-check and the source guidance of their report), so a workflow prepares
exactly what `chat` would, and every lookup they make runs on the blocking
pool. The refresh and that entry take the run's cancellation token (an API
cancel fires it and waits for the command): a fired token stops the builds
and ends preparation with `Aborted`, never an unresolved prerequisite or
an image failure. Squad passes a fresh token, because `squad cancel` drops
the evaluation's future. It is keyed on the session's image setup root
(`image_prep::image_setup_root`), the one rule every recipe read, provision,
hash and build uses (the Dockerfile checks and the workflow refresh
included): recipes are read from the root the image is built from. A lease session runs its provisioned content-keyed
images and refuses an agent outside them. Otherwise the agent's generated
Dockerfile is synchronized (a changed custom definition whose image was
already installed warns, naming `awman ready --agent <name> --build`). A
building runtime runs `image_freshness::prepare_session_images` for the setup
root: a repository's project image must already be installed
(`AgentRequiresProjectImage`, naming `awman ready --build`), a project-owned
folder's is built when missing; a launch rebuilds a stale image with the
warn-and-keep fallback and builds a missing one, while a workflow step only
builds missing images because its caller refreshed the pool's stale images
once. Whether an image whose metadata cannot be read fails closed is decided
by the pass's inputs, not by the caller's mode (`MissingImages::{Skip, Build,
BuildMissingOnly}` only says what happens to a missing image): a project-owned
setup root and a run that pins image identity (a squad directory task,
`SessionImageInputs::pinned`) fail with `ImageUnverifiable` on every path
(launch, workflow pool refresh, workflow step), while a repository reuses it
with a warning (WI 0163), reported once per pass. A repository whose base
cannot be inspected keeps its installed agent images with that warning, but a
missing agent image, whose inputs hash covers the base's id, fails as
`ImageUnverifiable` naming the base. A session whose images are pinned (a squad
directory task's prepared set, a worker lease's images, both carried on the
session as its `LeaseImageBinding`) carries that pin into
`SessionImageInputs::for_session`; its runs never refresh or build those
images again and only check their CLIs. A building runtime always reports image metadata, so
a typed metadata refusal there (a wrapper that did not forward
`inspect_image`) is `ImageUnverifiable` too, never an unchecked build. An importing runtime prepares through
the preparer of the root's image family (`with_setup_root`,
`AgentImagePreparer::prepare_for_run`: the launch falls back to `CheckOnly`, a
step to `ImportOnly`, and lost Apple Containers content is rebuilt once). Every
failed or refused stage is a typed `EngineError` (`ImageStageFailed`,
`ImageSourceMissing`, `ImageBuildFailed`, `ImageUnverifiable`; a custom
definition's wrapped by `custom_build_error`); the command layer maps every
image failure of a project-owned session to `ProjectAgentImageUnavailable`
through one mapping (`agent_launch::image_error`) used by launches and by
workflow prerequisites and squad steps alike, which names the project and its
`awman ready --project … --build` fix and keeps the engine error as its source.
`EngineError::is_image_failure` (beside the enum) decides what is an image
failure, recipe staging (`ImageRecipeUnusable`, `AgentRecipeUnwritable`)
included; cancellation keeps its own form. A
cancelled wait for an image build lease is `ImageAcquisitionCancelled`, and a
lease or receipt file that cannot be used is `EngineError::Data`. The CLI inside the image is then checked against the
definition's pinned major. Definition resolution, image lookups, builds and the
CLI probe all run on the blocking pool. `AgentImagePreparer::installed` follows
the same fail-closed rule: a failed existence lookup is `ImageUnverifiable`,
never "absent" (which would start a build or advise one) or "present"; the
builtin local builder asks it (and the installed identity) on the blocking
pool.

With an enabled compatible local builder, `SessionSetup` checks source input
hashes and builds missing or stale images,
even when an older copy is installed. Workflow prerequisite solves (static,
dynamic and worker leases) and squad evaluation use the same decision.
The prerequisite review reports pending builds and imports before preparation.
`ready --build` forces a refresh. The builtin local builder builds the base
and agent exactly as the runtime pass does: `SessionImageInputs::stage_project`
and `read_agent_recipe` → `agent_inputs` → `stage_agent` read, hash and stage
each recipe once under the source-store leases, the staged request is
retargeted to the source store and labelled from those inputs
(`BuildRequest::with_inputs`), and the host builder refuses an unlabelled
request and checks a project-owned context. No builder or runtime derives
labels by reading a recipe again. Launches without a usable enabled builder
retain their check-only behavior. Other sources retain their normal import behavior and
never select a substitute builder. Build and import remain separate stages;
successful build alone is not readiness. Source acquisition is not required
after an image is cached.

After freshness and pending-receipt handling, image preparation verifies the
installed image's complete acquisition source, platform and any required built
identity before opening import progress. A matching installed image is reused
without entering acquisition/import, even if the acquisition archive cache is
absent. Explicit refreshes, new builds and pending imports still acquire their
required content. Archive sources retain acquisition's replaced-file check.
An import progress row describes an actual acquisition attempt, never an
unconditional claim that an existing image is being imported again.

The Layer 1 `AgentImagePreparer` owns this lifecycle for one image: it resolves
the image's source once, derives a single `BuilderSelection` (local Docker,
local Apple, incompatible, unconfigured or disabled) from it, builds through
the `LocalImageBuilder` handle when the policy allows, and acquires with
provenance checks. `LocalImageBuilder` exposes build-time operations only; it
cannot start or run an agent, which stays inside the builtin runtime.

Local source builds bind an agent recipe's awman project-base `FROM` to the
current image family's base tag, just like runtime builds. This includes
older squad recipes naming `awman-workspace:latest`. Binding uses a private
temporary recipe while the source-store base lease is held; the saved recipe
and build context are unchanged, and freshness hashes use the saved inputs.

Image-source configuration belongs to the data layer (which also resolves the
session's builtin settings into process-wide and per-launch parts), acquisition,
build and import to the engine, and `ready` orchestration to the command layer.
Apple image freshness inspection accepts both the older `name/index/variants`
output (including supported Apple Containers 0.12.0) and the newer per-variant
manifest digests. An index digest can identify build inputs, but is never used
as a single-platform manifest receipt. A source build requiring such a receipt
must obtain it from inspection or the build itself. Invalid metadata diagnostics
identify the image, backend and failed field.
The builtin runtime itself is process-wide (state directory, embedded runtime,
ambient-override check), while network policy, vCPUs and memory are per-launch
settings taken from each session's effective config. Backends do not
silently switch sources or substitute Docker, Apple containers, an
installed Microsandbox runtime, a host agent, or a downloaded/extracted helper
when an operation is unavailable.

Acquisition is bounded and idempotent: each attempt resolves the same source
spec to the same endpoint/reference/credentials, stages into a fresh private
directory, and either commits a fully validated archive or nothing. Only
transport-shaped failures (connection reset, disconnect, truncation, stall,
5xx) are retried, up to a fixed attempt cap and an overall deadline that also
bounds each request; auth, config, certificate, digest/platform mismatch,
rejected-archive and missing-image errors are final on first occurrence.
Local copy, validation/decompression reads, cache hashing and lock waits now
check the same cooperative deadline. A successful attempt is checked again
before publication, and a reference is not renamed after an observed expiry.
Ready passes a caller cancellation token to a blocking import worker; dropping
the ready future also cancels that operation. HTTP connect, headers, token and
body waits poll the same control through an asynchronous transport and drop
the request on cancellation. Progress uses a bounded channel. Filesystem
syscalls and the platform DNS resolver cannot be preempted; executor shutdown
waits at most 100 ms for resolver work. Projection and import-lock waits check
cancellation. Once the SDK mutating import begins, it completes the import and
identity publication before reporting cancellation, avoiding orphaned writes
from a dropped extraction future. Native cancellation/crash scenarios remain
mandatory in WI 0123; these safe points do not prove a hard wall-clock bound
for SDK extraction or filesystem calls.

Archive leases cover cache lookup/publication, projection and SDK import.
Per-image shared leases cover launch planning until the SDK creates its rootfs
reference; imports and removals require an exclusive lease. The SDK catalog's
transactional image-in-use check then protects referenced images. A competing
mutation fails explicitly instead of changing a planned image underneath a
consumer. Cross-process lock tests do not replace native multi-VM validation.

### Builtin network policy

The builtin backend's guest network is a data-owned, engine-compiled policy,
not a host firewall or helper process. `BuiltinNetworkConfig`
(`src/data/config/builtin_network.rs`) is the persisted global/repo config —
mode (`none`/`allowlist`/`public`), allowed names, authorized host loopback
ports, and global-only nameservers/CA trust — validated and layered so a
repository config can only narrow the global ceiling, never widen it. The
engine compiles that into a `NetworkPlan`
(`src/engine/container/builtin/network.rs`), a pure function with no SDK or
VM dependency, so its rules are covered by hermetic tests independent of
hardware. The driver applies the compiled plan (never the SDK's own defaults)
to every session VM — foreground and background alike — at the SDK/VMM
boundary; enforcement happens in the SDK's user-space network stack inside the
host-side worker, which is the only place a guest packet is ever seen or
decided on.

## Key Components

### Session Management
`Session` is the core orchestration type that captures:
- Working directory and Git repository context
- Agent configuration and available agents
- Merged configuration (global, project, repo, task, environment, flags)
- Project membership and the invocation's project pin (absent for the Default project)
- Current `SessionState` (ongoing command execution, workflow state, errors)

The CLI is a single-session frontend (one session per invocation). The TUI and API frontends manage multiple sessions concurrently via `SessionManager`.

### Command Dispatch
`Dispatch` is the central command router. It:
- Maintains a canonical catalogue of all commands and flags
- Routes command strings to appropriate `Command` implementations
- Provides frontend-specific command hints and completions
- Ensures all frontends implement identical flag sets

### Trait-Based Delegation
Lower layers request input/output from higher layers via traits:
- `ContainerFrontend`: Handle PTY, stdin/stdout for container execution
- `WorkflowFrontend`: Handle user choices during workflow execution
- `InitFrontend`: Handle initialization prompts
- Similar traits for each command needing user interaction

This approach decouples business logic from presentation while preserving the ability to customize behavior per frontend.

A command owns its frontend for its whole lifetime. Commands that hand the same frontend to several phases or runtimes hold it behind a shared handle (`SharedWorkflowFrontend`) and pass clones; they never reclaim it. In exchange, a runtime must drop the frontend no later than when `AgentExecution::wait()` resolves, when the `wait()` future is dropped, or when the execution is dropped.

### Agent launch pipeline (WI 0165)

Every agent launch is assembled from the same Layer 2 steps in
`command::launch`, in the same order, whoever the caller is:

- **Mount access** (`workspace_access::admit_workspace_access`): the access
  the launch really gets (the requested access, read-only when the engine
  already is) and its refusals (a runtime that cannot mount read-only, an
  effective `docker()` grant with a read-only workspace). The effective
  grant is collected from every overlay source before this step, so a grant
  from configuration is refused exactly like one from the command line.
  Every launch runs it before
  its trust question, and it is the only place a launch's access is
  decided; the policy step reports its result.
- **Policy** (`LaunchPolicy::resolve_agent_policy`): the native start mode,
  effective yolo/auto, modes the agent cannot
  deliver and transport, with the admitted mount access. It has no side
  effects and is the only place those are decided.
- **Credentials** (`launch::credentials::resolve`, async): resolve the
  agent's credentials on the blocking pool, with the engine that enforces the
  launch's decided access (the same engine the build step uses). It never
  reaches the host agent. A workflow step alone calls
  `launch::credentials::workflow_step_guard` instead: the same resolution,
  and when a file-delivered credential is within the refresh threshold of
  expiry, one bounded, advisory host refresh (`security.md` trigger (c),
  its ping excluded from the session's and the step's plan roots) and a
  second resolution. Chat, `exec prompt`, authoring, audits and squad and
  dynamic leaders never request a host ping at launch. Once the backend
  registers the real session lease, a workflow leader with a near-expiry
  staged credential waits up to 30 seconds for the monitor's normal tick
  (trigger (b)), observing cancellation. Verify the staged file before
  starting. A still-valid token can proceed with a warning. An expired
  token cannot start a workflow agent. An unattended workflow expecting
  managed file delivery requires a readable file unless a provider
  environment override supersedes it.
  A rejected workflow step credential can use trigger (d) even before
  expiry. Retry once only with a replacement. A failed leader may retry
  once only with an independently replaced credential and no workflow or
  verdict output. Leader recovery cannot request a ping.
- **Build** (`launch::build_agent`): resolve the container options from the
  caller's run options and credentials, stamp a squad identity, then the same
  launch notices, read-only and native-mode reports, the build, and the
  launch facts only after the build (facts describe what was built, never
  only what was requested). It is the only caller of
  `AgentRuntimeEngine::build`. It is async for every caller: resolving
  (image inspection, settings staging), the check and the build run on the
  blocking pool with the reports buffered, and the reports are replayed into
  the caller's frontend afterwards, in order, including those written before
  a failure; the launch facts follow only on success. The workflow engine's
  `AgentExecutionFactory` launch methods are async for the same reason, so
  no step launch blocks the executor. Its frontend side is `LaunchReports`
  (messages and reports, no terminal), so launchers without an agent window
  of their own (the squad daemon's log, setup audits) report the same way;
  `LaunchReportFrontend` adds the agent terminal. The build step and custom-agent
  preflight use the same host-settings recovery (see "Host settings
  delivery"). A failed build returns a typed report after dropping staging.
  Only option resolution and the build are run again.
  Nothing earlier in the pipeline is repeated and no agent has started.
- **Run and stop** (`agent_runtime::session::run` for stdio,
  `session::stop_cancelled_agent` for every cancellation): a cancelled agent
  is interrupted, stopped and removed off the executor, and a failed stop is
  shown to the user. The workflow engine stops a step, a parallel group's
  survivors or an `on_failure` agent through
  `AgentExecutionFactory::stop_agent`, which takes the execution's
  `CancelHandle` and delegates to `stop_cancelled_agent` (no default; the
  engine reports a failed stop through its `WorkflowFrontend`); the squad
  countdown stops an expired leader the same way. Both native automation
  routes stop through
  `automation::launch::stop_by_deadline`: the same interrupt-then-stop,
  then the agent's exit, both bounded by the one saved cancellation budget.

`chat` and `exec prompt` (including queued project jobs) run the whole
pipeline as one module. A caller describes *what* it wants as a
`SessionLaunch`; the pipeline owns *how*:

1. **Admit** (`SessionLaunch -> Admitted`). No side effects; the only
   exceptions are the mount-scope and trust questions it may ask. Everything
   that does not depend on the agent comes before the trust question: the
   mount-access step, what the runtime can host
   (`workspace_access::require_runtime_hosts`: a named project's workspace
   and the protected Git view of every selected checkout, the same rule
   `exec workflow` admission uses), overlays and context scopes, and the mount-scope
   question (`MountScope::resolve` returns the decision, not just a path).
   After trust review it resolves the agent's definition once (its ACP
   support decides the transport), the policy, a named project's launch
   plan, a queued job's whole re-verification
   (project, sources and worktrees, definition and admitted image; once,
   here), and the settings profile's checks that need nothing on disk
   (`settings_profile::admit`). These admission checks precede worktree,
   lease, profile, image, credential and container creation. Exclusions that
   depend on a new checkout are resolved once that checkout exists. Launch
   plans, the job's re-verification and (in Prepare) context resolution read Git and
   the filesystem, so they run on the blocking pool (`launch::off_executor`).
2. **Prepare** (`Admitted -> Prepared`). Side effects in this fixed order,
   each owned by the tail or a guard that undoes it if a later stage fails:
   outputs, workspace (worktree, project checkouts, launch plan and leases),
   settings profile, image readiness (`ensure_image`; a queued job launches
   the immutable image it was admitted with), credentials, context overlays
   and system prompt, then the complete `AgentRunOptions`. The invocation's
   cancel is checked before the first step and between steps, and both slow
   steps race it: image readiness receives the token
   (`AgentEngine::ensure_agent_image` hands it to the preparer and to
   `prepare_session_images_until`, so a build or import in progress stops)
   and is dropped when it fires, and credential resolution is raced against
   it. A cancel shows the shared `cancelled_message` once and is `Aborted`
   (130); the tail undoes the worktrees, leases and profile already made.
3. **Start** (`Prepared -> Started`). Checks for cancellation (a launch
   cancelled while preparing starts nothing), then resolves the container
   options from the admitted definition, checks a queued job's mount union
   against them, and builds. The build is never raced against cancellation:
   it runs to completion, and only then does the start gate
   (`launch::start_gate`) decide. A launch cancelled by then disposes of the
   built instance, reports no launch facts and starts no transport (no
   terminal session, ACP channel or automation run); the tail settles
   prelaunch worktrees as for any cancel and the outcome is `Aborted` (130).
   A disposal that cannot be confirmed is reported as a warning, never as a
   removal. The same gate guards authoring sessions and the dynamic leader.

**Admitted definition snapshot.** Admission resolves the agent's definition
once (`ResolvedAgent`, an `Arc` of the definition plus its approved ping
program) and every later stage of that invocation receives the same value:
project preflight, image readiness, option resolution and the build
(`BuildRequest.definition`). Nothing re-resolves the agent by name after
admission, so a definition edited, re-approved or toggled between admission
and launch cannot combine with the policy it was judged under. A queued job
additionally refuses (`ConfigChanged`) unless the admitted definition equals
the job's frozen definition snapshot. Workflows hold one admitted definition
per agent name for the invocation (steps, `on_failure` agents, generated or
resumed workflows, dynamic leaders and squads all read it). Image recipe refresh,
image readiness and post-worktree capability checks use that same snapshot;
admitting a generated workflow reuses definitions already admitted for its pool.
Only an agent the
run never admitted, such as the merge-fix agent chosen at merge-back, is
resolved at launch and judged there by the same validator.

**Admission capability validator.** Whether a definition can deliver what a
launch asks for is decided by one pure function,
`AgentDefinition::validate_capabilities`, over the launch's capabilities
(runtime, launch mode, non-interactive, model, plan, yolo, auto,
the effective `docker()` grant, workspace access). `resolve_agent_policy` ends with it, so
every admission (chat, `exec prompt`, workflow steps and remediations, dynamic
leaders and their pool, squads, audits, authoring) refuses before any
worktree, lease, profile, image, credential, setup command or container
exists. The runtime-boundary check the option builders still run is the same
function plus checks that need the final argv. Refusals are typed: ACP on a
runtime that does not support it is `UnsupportedOnRuntime`, and a mode a definition cannot
deliver is `AgentModeUnsupported`.

**Project context fallback for custom agents.** The project section is
delivered through the agent's declared system-prompt delivery. A custom
definition with no delivery (no `[system_prompt]` table, or
`delivery = "none"`) is not refused: awman prepends the same rendered context
once, followed by a `---` line and the unchanged task, to the launch's first
prompt: the interactive seed, the headless task, or the first ACP
`session/prompt`. With no task the context is the seed; over ACP it waits for
the first prompt and is never a turn of its own. Composing it twice adds
nothing, and a native resume does not repeat it. awman never invents a
provider flag for it. First-party adapters without a delivery, and delivery
modes whose transport cannot carry the section (argv delivery over ACP,
`agents-md` without a declared directory flag), still fail preflight.
4. **Run** (`Started -> Ran`). Stdio and both automation routes take the
   agent's terminal I/O through `begin_agent_session` and release it through
   `finish_agent_session` after the output drained, on every path including
   launch errors. ACP takes no terminal: its updates, permission requests and
   diagnostics (including ACP stderr) go through the frontend's `AcpFrontend`
   and never to host stderr. Its two input methods (`request_permission`,
   `next_prompt`) are async, so a frontend waiting for the user never blocks
   the executor and the launch's cancellation still fires.

   Runtime execution waits for registered output readers after child exit,
   including launches without a mirrored terminal, before returning the captured
   tail for failure classification. Capture and terminal draining share the
   existing two-second post-exit budget. An unfinished capture is an explicit
   wait failure, never a complete transcript or evidence for authentication
   recovery; an earlier backend wait error remains the first error.
   A frontend resize subscription does not own the PTY: it remains usable
   while execution owns the master, and cannot prevent ConPTY from closing its
   output stream after the child exits.
5. **Finish** (`LaunchTail`). Settles prelaunch worktrees, confirms the
   native session, records the profile turn state by the one rule
   (`launch::turn_state`, which workflow steps use too) and leaves the
   profile. The first error always wins; later cleanup failures become
   warnings attached to it.

Both commands read their shared flags once (`launch::SessionLaunchFlags`,
including the settings profile, workspace access and cancellation), and a
`SessionLaunch` carries them unchanged; `exec prompt` adds only its task,
output directory, prerequisites and a queued job's admission. Both present
through the one `SessionLaunchFrontend` trait. A permission mode flag is one
`ModeRequest` (its value and whether the caller supplied it) wherever it is
read.

`agents attach` builds nothing, but binds a running agent's terminal through
the same `begin_agent_session` / `wait_output_drained` /
`finish_agent_session` calls, so it presents and releases the terminal like
every launcher. Its cancel ends only the local attach client, never the
agent, so it does not use `session::run`, which stops a cancelled agent.

Callers that launch several agents admit all of them before any side effect
and then assemble each launch's run options themselves, because what they
mount genuinely differs:

- **Workflows** (`command::commands::workflow_admission`). One
  `WorkflowAdmission` per invocation holds what every workflow of it is
  admitted against: the flags, the `--overlay`s (parsed once and reused by
  the run), the caller's `ProfileScope` (an unowned caller, or the owner with
  the command's profile) and the `WorkflowAccess` (the command's access and a
  named `--plan`), which it hands to the step factory so each step launches
  with exactly the access it was admitted with. A static workflow is
  admitted once, after one preflight plan names its agents for the trust
  review: runtime (a named project on the daemon that owns its bindings,
  setup/teardown containers and never with a command-level read-only
  workspace, worktree Git mounts, and a worker lease's workflow policy:
  no setup or teardown, only granted overlays), owner-local settings
  profiles, a named project's `repo`/`repos` selectors, context scopes and
  overlays (with the command's `--overlay`s), concurrent settings profiles,
  every step and `on_failure` agent from its one resolved definition
  (transport, the policy step with its mount access, and the settings
  profile's checks that need nothing on disk, `settings_profile::admit`),
  and a named project's launch plan for every agent. Every agent is named by
  one precedence (`Workflow::launched_agents`: step, workflow, then the
  invocation's configured agent; an `on_failure` agent that resolves to none
  runs the fallback agent), returned as one `LaunchedAgent` list (label,
  agent, and the step or remediation it came from) that admission, the
  prerequisite plan and the Dockerfile check all read; an `on_failure` agent
  is admitted with the access the step factory launches it with. A dynamic
  run admits its leader and every agent offered to it (`check_dynamic`)
  before the leader runs (a dynamic and a squad leader are offered the one
  list `workflow_preflight::offered_agents` builds from the configured
  agent-to-models map, matched case-insensitively, or from discovery: the
  listing the leader is shown is the list admitted and prepared; the
  command's overlays are collected once, `WorkflowAdmission::
  collected_overlays`, and that set is both checked and launched with), then admits the generated workflow with the same
  `check` inside the leader's repair loop, so the leader gets every refusal
  back to correct, typed (`WorkflowRepairLoop::record` takes the
  `CommandError` and renders it only for the repair prompt; an exhausted
  budget is `WorkflowRepairExhausted`, which keeps the last refusal's class
  and code); a resumed workflow is admitted the same way. Only a missing
  project Dockerfile (`AgentDockerfilesMissing`) is checked after the loop:
  the leader may not create one. Because the resume answer decides what is
  admitted, a run plans its worktrees without side effects
  (`ProjectWorktreePlan`, `WorktreeLifecycle::open` only compute paths and
  names), asks its mount-scope, existing-worktree and resume questions from
  the saved state at that path, admits, and only then takes the run lease,
  discards a saved run the user chose not to resume, prepares
  prerequisites and prepares worktrees, so a cancelled question leaves
  nothing behind. The questions read the plan's primary; the leased set owns
  it. Static and dynamic runs share that preparation
  (`prepare_run_worktrees`: a named project's whole set through
  `ProjectWorktreeSet::prepare`, the one path tests exercise too, or a
  Default run's one worktree, both on the blocking pool; then
  `ProjectRun::open` for the one immutable project plan and its leases). The
  step factory resolves the same policy again for its run options (where it
  can no longer refuse), then uses the shared credentials and build steps.
  Every agent definition admission reads is resolved on the blocking pool
  first (`WorkflowAdmission::definitions`, `AgentDefinitions`) and handed to
  `check`, `check_dynamic` and `policy`, as the step factory resolves its
  step's; a leader's `workflow.toml` is read off the executor too
  (`load_generated_workflow`), and leader discovery
  (`filter_available_agents`) and a squad import reuse resolved
  definitions or run on the blocking pool. A run's frozen work item is
  staged in one place for static and dynamic runs: after admission and the
  prerequisite step, never under `--check-prerequisites`; the resume
  question is keyed on its unstaged context (`frozen_work_item_context`).
  The step factory's authentication recovery and agent stop are async, so
  neither blocks
  the executor.
- **Authoring helpers** (`new`, `edit`, spec drafts) check the runtime rule
  (`project::authoring::require_authoring_runtime`: a container-class
  runtime) first, before any question or lookup. Their admission
  (`project::authoring::prepare_authoring`, before any title, kind or
  summary question, since none of its decisions depends on the answers, and
  before any seed or draft exists; a destination check follows once the
  path is known) refuses a command that writes the workspace
  (`AuthoringRequest::writes_workspace`) under a read-only mount, runs the
  mount-access step, then asks the mount-scope question
  (`edit::require_repository_mount`: every authoring session mounts the
  whole repository), then the trust review and the policy step, and admits a
  named project's launch plan and leases; the trust check, policy, plan and project
  store reads run off the executor, as does context resolution
  (`agent_session::resolve_context`). They run the agent with
  `launch_policy::agent_session::run_agent_session` (the shared
  `session::run`): image readiness, then credentials (resolved by the
  engine that enforces the decided access, which also builds), then the
  build, as in Prepare. Each failure is reported once, by the step that
  failed, with the command's label; `new spec` adds no second report. The one deliberate exception is a
  remote work item's draft edit (`spec_service::run_remote_spec_edit`): its
  draft must exist between credentials and the build, and its draft sync
  runs beside the agent and reports to the frontend while the agent runs,
  which the shared runner's exclusive hold on the frontend does not allow.
  It uses the same image and credentials steps, launching message,
  terminal hand-off and cancellation stop (`session::stop_cancelled_agent`)
  as every launch.
- **The dynamic leader's Workflow Control Board** (Ctrl-W, or a countdown's
  board) maps its answer by one rule (`leader_board_outcome`): Esc keeps the
  leader running and the frontend rebinds its PTY; advance, restart, pause
  and abort stop it through the shared stop step; a board that could not be
  read (Ctrl-C answers `Aborted`) stops the leader the same way and ends the
  run with that error (130), as the static engine's board does. A leader
  that the user aborted, that failed, or that exited without writing its
  workflow ends the run typed (`DynamicLeaderAborted`, `DynamicLeaderFailed`,
  `DynamicLeaderExited`, the last two naming `--leader`).
- **Remediation countdown entry.** Setup and teardown have no control board
  before a countdown. Both silence and reported-status countdowns discard the
  finite request-queue snapshot at that entry boundary, including a request
  that raced an earlier empty poll in the outer select. Later requests still
  dismiss the visible countdown. Workflow steps retain their queued board
  requests; countdown duration, authority and agent-stop rules are unchanged.
- **Squad leaders** are admitted with their pool by the same
  `WorkflowAdmission::check_dynamic` (squad's implied yolo), together with
  the task's context scopes and a project job's agent, before any lease,
  image, credential or container; then the shared credentials and build
  steps run in the squad evaluator, and each generated workflow is admitted
  inside the repair loop. The run's admission is the workflow command's own:
  the evaluator builds the `ExecWorkflowCommand` its generated workflow runs
  as first and admits through `ExecWorkflowCommand::run_admission` (the one
  constructor, `ExecWorkflowCommand::admission`, with the command's flags,
  profiles and access), so the leader, its pool and the generated workflow
  are admitted with exactly what the command runs with. A run's leader is
  resolved by one rule (`resolve_leader`, which also returns where the
  leader came from: the task, `defaultLeader` or the session default): the
  task's agent (a typed `SquadTaskAgentInvalid` names `awman squad edit`),
  then `workflows.dynamic.defaultLeader`, then the session's default agent,
  else `SquadLeaderMissing` naming `awman squad edit` and the
  `awman config set … --task <task>` fixes; its model comes from the task,
  the default leader, or `workflows.dynamic.agentsToModels` matched
  case-insensitively. Both settings come from the task session's effective
  config (the task's own file over a Git-backed task's repository file and
  the global file, under env), read by the dynamic run's rules: the default
  leader by `configured_default_leader` (one parse; a malformed value is
  `DefaultLeaderInvalid` naming the layer and the command that rewrites it,
  `--task <task>` for a squad task) and the pool by
  `agents_section_for_leader` (a global map skips an agent with no recipe
  with a warning, any other map fails). A leader chosen by `defaultLeader`
  carries its `LeaderOrigin`, so `check_dynamic` attributes its refusal to
  the setting (`LeaderConfigured`, naming the `--task`/`squad edit` fixes).
  A run's pool is computed once (`LocalTaskEvaluator::run_pool`): the
  leader, then the agents offered to it (that map, or discovery, which reads
  recipes and definitions on the blocking pool). The task directory and its
  image context are compared off the executor, and a path that does not
  resolve is `SquadTaskContextMismatch`. A Git-backed task's pool agents need
  their repository Dockerfile; a directory task's recipes are task-owned and
  written by its image preparation, so its configured agents (and, without
  a pool, its leader candidates) are checked by definition, and that one
  list is what `prepare_run_images` prepares: a recipe the pool does not
  offer is not built. A preparation failure keeps its type
  (`SquadImagePreparationFailed` only adds the build log and reports the
  wrapped failure's class, code, exit and stage), and the task-context and
  legacy-recipe refusals are typed (`SquadTaskContextMismatch`,
  `SquadLegacyRecipesRefused`). The evaluator makes the generated workflow's
  images ready (refreshing a stale one once, reported against the run) and
  hands the workflow to that command with its admission
  (`with_caller_admission`: the workflow as admitted, its agents and whether
  its images are prepared). The command runs that workflow: it never reads
  `workflow.toml` again (the path only names the run's worktree and state)
  and never admits it twice, so the run is neither admitted nor prepared
  twice. A directory task's pinned images are handed over too
  (`with_lease_images`) and keep their CLI check. A named-project task's leader may decide its
  verdict, but a triggered project task is refused
  (`SquadProjectWorkflowUnsupported`) before its workflow is validated or
  any step image is built. The squad engine only seeds the task directory
  and drives the built leader unattended.
- **Readiness/setup audits.** The init and ready engines (Layer 1) own the
  audit phase but not how its agent launches: Layer 2 hands them an
  `AuditLauncher` (`launch::audit::CommandAuditLauncher`) through their
  options, as it hands them the image builder. It runs the policy step (the
  definition's `auto` mode as a default, so the agent can edit its
  Dockerfile; a definition without one launches with a warning; never yolo), the
  credentials step (resolution only, off the async executor) and the build step;
  the engine
  runs the built agent with `session::run`. The frontend binds the audit's
  I/O and session lifecycle with one required method,
  `AgentImageFrontend::audit_session`: terminal frontends return the same
  `LaunchSessionFrontend` lifecycle as every stdio launch, frontends with no
  terminal return `AuditSession::detached`, and wrappers forward it. Its cancellation is the
  invocation's token, handed down in the engine options like the launcher
  (a closed tab, an API cancel request, or Ctrl-C in the CLI: the CLI
  frontend cancels the command's token on Ctrl-C for a local run and waits
  for the command, which stops and removes its audit agent; a relayed run
  forwards the interrupt to the daemon). Layer 2 never reads process
  signals (see "Interrupts" under Layer 3). Ready
  carries the launcher, its project scope and the audit's effective `docker()`
  grant / `--headless` as `ReadyEngineOptions::refresh: Option<RefreshAudit>`, so a
  run that cannot audit (session setup, plain `ready`) has none of them; init,
  which may always audit, sets its project scope once the audit is accepted
  and its plan admitted. A project audit is admitted by one helper
  (`project::setup::admit_refresh_audit`: the refresh scope, then the launch
  leases); `init` and `project setup` report a refusal as the audit's launch
  failure (`admit_accepted_audit`), and `ready --refresh` fails with it. Both
  engines map an audit's result to its step status with
  `agent::audit::audit_status`. A launch failure (including an audit image
  that could not be prepared, carrying its typed error), an agent failure and
  a cancellation are reported as distinct `AuditRunFailure`s with one step
  status each; `project setup` reports a cancellation as
  `AuditOutcome::Cancelled`.

Every agent launch therefore runs the same policy, credentials and build
steps, and no code outside `launch::build_agent` builds an agent container.

An implied yolo (API/worker defaults, `--dynamic`, squad) has the effect of an
explicit `--yolo` for every agent; no definition asks for more.

A permission mode the agent has no flags for, or that this launch cannot deliver
(an interactive OpenCode 2.x session with a model; `AgentDefinition::mode_gap`),
is never silently dropped: an explicit `--yolo`/`--auto` is refused at admission
(and an explicit `--yolo` again in the engine, as defense in depth: every launch
has a policy step). A defaulted one is not in effect: no flag is passed, ACP
permissions are not auto-approved, and the user is warned.

Workflow steps cannot run over ACP: the workflow engine owns each step's
execution, which ACP's driver would need to own. Workflow admission decides
each agent's transport with the resolver `chat` uses
(`LaunchPolicy::resolve_launch_mode`). When `agents.launchMode` is `acp`, it
refuses a workflow with an agent that supports ACP before any container
starts (`WorkflowAcpUnsupported`); an agent that lacks ACP follows
`agents.acpFallback` (refused as `WorkflowAcpFallbackRefused`, or warned once
per agent per invocation). `--automation` with an ACP launch is refused at
admission.

A dynamic run whose leader comes from `workflows.dynamic.defaultLeader`
reports a leader that is unavailable as `LeaderConfigured`, naming the key
and file and the `--leader` override (a squad run names the task's
`--task` and `squad edit` fixes instead); it keeps the refusal's class,
stage and code. The leader's origin travels with it (`LeaderChoice`/`LeaderOrigin`,
carried in `LeaderSelection` and in the dynamic `WorkflowPreflightPlan`), and
each of the leader's own failures is attributed where it arises: its trust
review, its missing Dockerfile, its admission (`check_dynamic` admits the
leader, attributed, then the offered agents, which are not) and its image
preparation. A refusal of the run itself, or of an offered agent, is never
attributed to the leader.

A Default worktree run gives every step the protected Git view of the
repository's common Git directory (restricted by the step's access), and
the dynamic leader the read-only form of it. The linked-checkout view is
mounted at its host-absolute path, so only a Unix host does this: a Windows
host's path has no spelling in a Linux guest, and its agents run without it.

#### Workspace exclusions

`workspace.excludedDirs` and `workspace.excludedFiles` are optional string
lists, both empty by default. They filter the live workspace presented to
one container. They are independent of HOME-relative settings copies
(`agents.hostSettings.overrides.<agent>.exclude`), Git ignore rules and
the image build context. A launch with no applicable rules keeps the same
mounts, reuse identity and output.

**Layer 0 owns resolution.** Keep the invoking session's declarations when
switching to a subdirectory or linked worktree. Keep all bindings' rules in
the invocation plan. For each launch, use the authorized checkout, guest
mount root and effective access of each selected binding. A workflow's
`repos` view selects bindings before any exclusion lookup. Changing the
primary, `repo` or guest working directory never rebases a rule. The base is
normally `/workspace` or `/workspace/repos/<slug>`. A phase mounted elsewhere
uses its actual mount root. Setup and context mounts are outside this set.

1. Evaluate global entries afresh under each selected root, even without
   repository or project configuration. Silently discard valid entries
   absent from that mount or outside the selected set before merging,
   conflict detection or capability checks. Never widen a mount or probe
   omitted checkouts for matches. A miss produces no target, placeholder,
   allocation, message or refusal.
2. Add each repository's own `.awman/config.json` entries to its mount
   only. Use the per-binding policy inputs for **every** bound repository
   in both `primaryRepo` and `project` setup. Missing files contribute nothing.
3. Add project entries to each selected repository, then environment and
   `--set` additions in order. All non-global entries apply even to
   missing paths. Empty lists, resets and unsets affect only their own layer.

Validate literal relative components before joining. Within and after each
addition deduplicate by owning mount and normalized relative path, retaining
first position and all contributing sources. Reject conflicting kinds before
collapsing descendants under an excluded directory. Each `WorkspaceExclusionPlan`
records the binding, host and guest roots, access, relative and guest targets,
kinds, presence, identities and sources.

Resolve directory overlay conflicts against these targets before rendering
mounts or checking support. Compare normalized host sources for exposure and
guest destinations for coverage, including ancestor and descendant overlaps.
Keep each mapping's sources through deduplication. A direct `-o`/`--overlay`
request (including its TUI or API equivalent) wins for that mapping for this
launch only, even if also configured. Override only the overlap. Otherwise
keep the exclusion and omit the conflicting mapping, regardless of file or
layer order. Preserve sibling rules, other mounts and read-only restrictions.
Return one warning per distinct conflict naming the path, sources and decision.
No exception is saved. Independent mount checks apply to the final union.

**Layer 2 coordinates launches.** Use the same resolver for chat, prompt,
workflow leaders, steps, setup, teardown, remediation, retries, resume and
recovery, including squad and worker launches where admitted. Preflight all
known views before any setup or agent executes and re-evaluate for each
actual launch. Deliver warnings once via `UserMessageSink` at
`MessageLevel::Warning`. Layer 3 displays the shared settings and diagnostics.

**Layer 1 enforces the plan.** An excluded directory starts empty at its
usual path. An excluded file starts absent and can be created privately.
Writable storage supports the unprivileged image user, executables and
symlinks. Read-only access covers exclusions too. Other workspace edits stay
live. Each target gets private storage outside the checkout for one container,
shared only by its processes and discarded on exit, including forced stops.
Each new container starts fresh, including a second container in one workflow.
Never rename, delete, move or create host content to implement an exclusion.
Refuse any surviving rule the selected runtime cannot enforce before execution.
See [workspace isolation](security.md#workspace-exclusions) for validation,
qualification, cleanup and reuse.

#### Protected Git view (WI 0148)

Every launch that mounts a Git checkout, whether the main checkout or a
linked worktree, Default or named project, agent step, leader, audit,
authoring session or phase container, takes its Git metadata mounts from one
typed plan. The security contract (what is protected, what is restricted and
what is not guaranteed) is in `aspec/architecture/security.md`, "Worktree Git
metadata protection". The layering is:

- **Layer 0 (`data::git_layout`).** `ProtectedGitLayout` is the immutable
  description of one authorized checkout: its kind (main or linked), checkout
  root, common Git directory, own administrative directory, registry and ref
  storage format. `ProtectedGitMounts` is the ordered, versioned list of
  mounts derived from a layout, a guest workspace path and the admitted
  access; each mount has a typed role. It classifies any host path as shared
  store, own operational state, structural linkage, registry, foreign
  administration or common configuration, decides whether two mounts are one
  of its own exact nested pairs, and yields the plan's identity digest
  (`PROTECTED_GIT_PLAN_VERSION` is part of it). `MountedRepo` carries the
  plan for its repository; `ResolvedProjectWorkspace::validate_layout`
  admits overlaps only between mounts of one repository's own plan.
  A writable linked checkout also exposes its read-only pointer file at
  the verified checkout path so Git can resolve its own registration.
  The host source is derived from the checkout root. The registration
  never authorizes another directory.
- **Layer 1.** `GitEngine::protected_layout` derives the layout on the host,
  reusing `validate_worktree_owner` for a linked checkout; it reads no
  guest-written pointer to choose a source and refuses an unsupported
  layout. `engine::container::options` converts the plan to mounts, carries
  it in `ResolvedContainerOptions`, admits its exact nested pairs in the
  final mount-union validation (the same shape as the settings/skills
  exception), and refuses any other mount that aliases protected metadata.
  That validation runs on every backend create, read-only or not. A runtime
  reports `AgentRuntimeEngine::protected_git_view` when it requests nested
  read-only directory and file mounts for best-effort protection, never inferred from
  another capability. Each backend emits the
  plan's mounts parent-first and labels the container with the plan
  identity.
- **Layer 2.** `command::commands::worktree_overlay` admits a typed plan for a verified
  Default worktree. The shared agent option builder derives its final plan
  at the admitted access and guest path for session worktrees, workflow
  steps, leaders, audits and authoring sessions alike. Phase containers and
  cancelled-cleanup recovery derive it at their own guest workspace path;
  recovery never trusts a persisted mount tuple.
  `project::launch_plan` attaches each binding's plan. Admission
  (`require_runtime_hosts`) refuses a runtime without the capability before
  any worktree, image or container exists. Reuse of a running container
  compares the plan identity and refuses a mismatch with stop/recreate
  guidance.
- **Layer 3.** Frontends render the shared refusals and warnings; none holds
  protection logic.

The plan never changes host permissions, never repairs or reconstructs
metadata, and adds no check between steps or at teardown. Its single host
write is creating an absent, empty `worktrees` directory for a writable
main-checkout launch, which is the mount point of the registry protection.
Host Git transport hardening (`engine/git/remote_push.rs`) and HEAD/index
publication (`data/fs/git_metadata.rs`) are unchanged.

#### `docker()` grant

Host Docker access is the typed overlay `TypedOverlay::Docker`, parsed with
no arguments by `data::config::overlays`. Collection keeps the source of
each declaration; `CollectedOverlays` exposes the effective grant (declared
by a granting source: the invocation's `--overlay`, `--set`,
`AWMAN_OVERLAYS` or global configuration) and the requests that did not
grant (repository or project configuration, workflow files, generated
workflows, squad tasks). Command code computes the effective grant once,
before mount-access admission, and passes it as the existing
`AgentRunOptions::allow_docker` value to policy, capability validation and
the Docker backend's bridge; nothing else sets that value. `command::launch`
build emits the expanded-rights warning for every execution built with the
grant, and the running-container reuse path emits it again for each reused
execution. Ungranted requests produce a warning naming their source.

Agent settings, credentials and skills are mounted under the image's
effective `HOME`, decided from the image alone, never guessed from a
Dockerfile. Each backend returns it or refuses with `ImageHomeUnknown`:
Docker and Apple read only the image config (a declared absolute `HOME`, else
`/root` for a root user; a non-root user without a declared `HOME` is
refused); builtin reads the image rootfs, so it also accepts the user's
absolute home from `/etc/passwd` and refuses an image with neither.
A missing image is `None`; a backend reports every other lookup failure (the
CLI missing, failing or printing an unreadable config) as an error, and
`ContainerRuntime::image_home_dir` is the one place those become "unknown"
(the agent runs at `/root`).

A settings profile serves one container at a time. Workflow admission
(`Workflow::validate_concurrent_profiles`) refuses steps that may run at once
with the same agent and profile, with an error naming both steps and the
`depends_on` fix.

Runtime wrappers (`DeferredBackend`, `CommandOwnedRuntime`) implement every
backend operation explicitly. Operations whose absence changes behavior
(`remove_agent_checked`, `import_image_in`, `probe_agent_cli_version`) have
no trait default, so the
compiler requires every runtime, wrapper and test double to implement or
forward them.

### Workflow prerequisite lifecycle

Workflow startup owns one preflight plan, one probe pass and one aggregate
report. The plan includes agent images alongside setup/teardown credentials,
Git requirements and container tools. Static workflows select their resolved
step agents; fresh dynamic workflows select the leader and every agent offered
in its available-agent list. Resume selects the saved workflow's concrete
requirements without requiring a leader image.

All checks use `PrerequisitePreflight` and the serializable
`WorkflowPrerequisiteReport`. Command orchestration presents one initial
review, resolves explicit flags, remembered decisions, policy and mode defaults,
and prepares approved images before any leader or workflow agent starts.
Image setup has no separate modal or post-leader build pass.
For building runtimes and enabled local source builders, the initial image
review compares the same input hashes as preparation, including the effective
agent recipe after generated-Dockerfile synchronization and the project image
on which it depends. Stale or unlabelled images, and agents whose project image
needs rebuilding, are reported as requiring preparation, never satisfied merely
because their tag exists. Inspection failures remain unknown. The review does
not write recipes, download them, build, import, or alter build receipts.
Preparation preserves the installed-image fallback after a failed refresh and
records the remaining stale/unknown state in the final report; dynamic scope
narrowing accepts that prepared fallback without retrying the failed build.
`--check-prerequisites` uses the same plan and probes without granting
credentials, building/importing images or creating a worktree.

**Checkout naming review.** Naming is part of this one initial review, not a
separate wizard or a later stage. The order is fixed:

1. *Read-only planning.* Resolve the work item and the pinned naming policy,
   generate the name of every checkout the run will create, look up this
   owner's recorded allocations and probe availability. Nothing is written,
   locked, built, committed or created; draft names live in memory.
2. *Review and edit.* Whenever an interactive run will create a branch or
   worktree, the initial review is shown, including when every check is
   satisfied, the check list is empty, nothing collides, or an automatic mode
   would otherwise skip the questions. It lists the branch and worktree name of
   **every** repository of the run (the one repository of a Default session;
   the primary and every secondary of a named project, whether or not a step
   mounts it), outside any collapsed group of satisfied checks. Explicit,
   pull-request-head and reused values are labelled as such and a value that
   does not apply is explained, never invented. Enter keeps its meaning
   (satisfy the unmet prerequisites, or start when there are none) and accepts
   every displayed name. `n to edit branch/worktree names` is offered beside it
   from the first display, before any prerequisite is satisfied.
3. *Remediation.* The existing prerequisite questions and image preparation,
   unchanged, only after the complete draft validated.
4. *Allocation.* The run lease, then exclusive creation with the accepted
   per-repository values, which are recorded as allocated and never recomposed
   from a shared name.

`n` opens one editor inside the same flow: every repository with its branch and
worktree fields, the read-only repository-key parent and full destination, and
its warnings. It is arrow-navigable and scrollable; any field can be selected
and its prefilled text edited, in any order and any number. Enter commits the
field to the draft, Esc cancels that field edit, and Done/Back (or Esc outside a
field) returns to the refreshed review without satisfying or creating anything.
Reopening restores the draft and the cursor. Cancelling the review aborts
without side effects; Ctrl-C cancels the command. There is no per-name
confirmation and no chain of per-repository dialogs.

- A branch edit re-derives that repository's worktree suggestion until the
  worktree field is itself edited; afterwards both are kept. It never changes
  another repository's values.
- Edited values are explicit choices: validated, never slugified, re-prefixed or
  suffixed behind the user's back. The worktree field edits the leaf only; it
  stays one component under the unchanged, authorized parent.
- Explicit branch arguments and same-repository pull-request heads are shown
  read-only; generated worktree leaves and synthesized branches stay editable.
- A known conflict appears in the review and the editor as a warning naming the
  conflicting branch or path and its repository, with the free suffixed
  alternative already in the field. An invalid edit or a later conflict names
  the field and repository, keeps the whole draft and offers an updated
  alternative. A conflict discovered during allocation returns to this review
  with completed prerequisite work kept. Other Git and I/O errors remain
  distinct failures.

Layer 2 owns the overview data, the warning and error wording, the validation
loop and the typed decision (`continue`, `edit_names`, `cancel`); a boolean
answer is not sufficient. Layer 0 owns the serializable review, editor request
and editor action, which are carried unchanged through daemon relays. Frontends
(TUI, local CLI, relayed CLI) render and edit that shared draft with the same
browse/select/edit/return experience; they never generate a name, derive a
suggestion or check a collision.

Every other interactive path that creates a generated checkout (a session's
generated branch, pull-request or auxiliary project worktree, and moving a
worker run into the user's repository) presents the same review and editor
before its first side effect. Attaching to an existing worktree or resuming a
recorded allocation creates no new name and asks nothing new.
`--check-prerequisites` reports the planned names read-only and offers no
editor. Unattended routes never show the review: they allocate automatically
as described in [Repository checkout naming](#repository-checkout-naming).

Generation can only narrow the prepared scope. It projects the original report,
drops unused grants and validates image membership without rerunning startup
probes or asking again. An unreviewed agent is rejected; an unapproved credential
remains unavailable under the unresolved policy. The bounded, noninteractive
credential freshness recheck immediately before teardown remains separate from
startup consent and can never widen it.

### Terminal transport and execution records

`data::terminal` owns the single `awman.terminal.v1` codec. The existing endpoint,
base64 bytes, snapshots, resize, ownership and reconnect behavior remain shared
by all clients. Guarded `submit_turn` and `close_execution` use typed UUID request
identities and execution/revision fences. Notifications are `automation_state`
(flattened snapshot), `turn_accepted`, `turn_result`, `execution_closed`,
`execution_replaced` and correlated `operation_error`. No legacy codec or
protocol negotiation is introduced. Guarded mutation methods require the
owner's terminal input control.

Layer 0 stores execution, turn and dedup records on the existing shared SQLite
connection. Command records project automation from `active_execution_id` rather
than keeping a second mutable snapshot. A pending lifecycle projection is bounded
recovery metadata for the existing event log. Layer 2 supplies already-decided
state, owns admission and publishes only after commit and acknowledged log flush.
Layer 1's hub provides deferred finalization and execution-bound producer handles;
it neither writes records nor decides readiness. An absent automation controller
refuses guarded requests without writing task bytes.

### Restart recovery and container cleanups

`command::recovery::RestartRecovery` (Layer 2) is the only place that decides what
becomes of a command that was running when awman stopped, for pushed and pulled
commands alike. It runs at every start of the daemon and of its worker feature, and
touches only the database and the data folder. Before it changes any status it writes a
`command_cleanups` row (Layer 0) for each such command: "its containers are not
confirmed gone". `claim_next_command` starts nothing in a session with such a row, so
no crash point lets a command run beside the containers of an earlier one. A stop that
is not confirmed while the daemon runs writes the same row.

`command::recovery::ContainerCleanups` runs as long as the daemon and works through the
rows: it lists the command's containers in every state, stops them, first with a grace
period after a restart and then with a kill, and retries with a growing delay. Only a
successful listing that shows none removes the row, and never while the command's own
code can still launch one. What waits for that runs then: the teardown of a cancelled
workflow, the release of settings profiles and the close of a draining session. No
trouble with the runtime is an error of the start; an unusable database is.

### Leases and their fence

A lease on a work server's job and an external owner's lease on a session are
the same thing in two directions, so both use `engine::lease`:

- `LeaseClaim::against` is the one rule for who gets a lease: renew, take over
  or lost.
- `LeaseFence` is the run's side: an expiry by the monotonic and the wall clock,
  a one-way latch, and a token that fires when it closes. A late renewal never
  opens it again.

`command::session_leases::SessionLeases` (Layer 2) owns owner leases. Its table
says who may do what; routes only translate. It keeps these orders:

1. *A renewal is written before the fence is extended.* A failed write leaves
   the lease to end on time.
2. *Expiry, takeover and release share one path.* One transaction changes the
   lease row, cancels queued commands, marks the running ones with the reason
   and adds a cleanup row for each. Only then containers are killed, so a stop of
   awman at any point leaves the session blocked and not open.
3. *A result and the end of a lease are ordered by the database.* A worker seals
   a completion (`seal_completion`) before it writes its sidecar. A lease that
   ends later leaves a sealed completion alone and still cleans up its
   containers; one that ended earlier turns the result into `cancelled`.
4. *A worker asks again when it claims a command*, and `CommandOwnedRuntime`
   refuses to build a container once the fence is closed. A launch that had
   passed that check is found by the cleanup, which lists containers in every
   state until the command's own code has ended.

### Native automation ownership

The shared `ExecutionController` (Layer 2, `command::automation`) is the only owner
of automation admission, turn reservation, credential-operation state and
execution lifecycle; it is installed once into `TerminalOperations` by the daemon
runtime. A pure admission cell derives the status tier (`full` native, `best_effort`
OSC 7501, `none`) from ordered observations; every tier change invalidates readiness,
and `--automation=require_full` is re-evaluated under the same lock immediately before
each delivery and again at writer ingress. Admission order is: owner-local check, dedup
lookup, current-state checks, validate/encode, reserve turn + dedup + submitting
snapshot atomically, publish, ingress recheck, one write; delivery is never retried.
Layer 1 supplies adapters, the native channel reader and OSC decoder, and the hub's
deferred finalization and execution-bound producer handles; Layer 0 owns the records,
the SQLite store on the shared connection and the OS execution leases. Headless
automation reserves exactly one durable turn before the one-shot runs and requires
identity, a correlated native outcome and exit 0. Recovery runs before generic command
recovery: an unacknowledged turn becomes `delivery_unknown`, an acknowledged one
`execution_lost`, and a command is never re-queued.

`chat --automation` is the single sanctioned API-interactivity exception: a
daemon-owned PTY reachable only by the local owner (see `aspec/uxui/cli.md`). The
terminal's lifetime belongs to the execution, not to the HTTP request or any viewer.
Credential-update controller operations and replacement drivers are not part of the
advertised surface until native consumption is evidenced.

## aw (agent-wasm) built-in

`aw` ([prettysmartdev/aw](https://github.com/prettysmartdev/aw)) is a first-party
agent defined by one arm in `engine::agent::first_party` and reserved in
`FIRST_PARTY_AGENT_NAMES`. Every consumer goes through that definition; no
frontend or route has aw-specific behaviour. The contract was reviewed against aw
source `865cf6d931f9a43afaf596b4e7cff790016e0c81980512c5772d9329229ddce4` and
targets aw v0.3.0. Security rules are in `security.md` ("aw manifests", "aw
settings profiles" and the aw paragraph of the `HostAgentPinger` exception); the
user-visible surface is in `aspec/uxui/cli.md` ("The aw built-in").

aw has no login and no awman-shipped manifest. Setup is a manifest the user
creates on the host (usually with `aw init`); keys are environment variables its
model hook reads, delivered only through user-authorized `env(NAME)`/secret
overlays. awman never runs first-use setup, never merges or rewrites a manifest,
and never widens a grant.

### aw definition and argv

| Field / capability | Value |
|---|---|
| `display_name`, interactive entrypoint | `aw`, `["aw"]`. Native chat is the only interactive transport; `-s`/`--stdio` is never added. |
| Interactive seed | `--message TEXT` as two argv elements (the value may start with `-`). Never a positional argument. |
| One-shot | No separate non-interactive flag; `headless_prompt_flag = -p`, prompt in argv. |
| Output | `Text`: answer on stdout, tool activity on stderr, no structured step activity. |
| Model | `--model NAME` (`SpaceArg`). |
| Yolo | `--approval allow-all`. |
| Auto, plan | No equivalent. `--plan` and an explicit `--auto` are refused (`agent_mode_unsupported`; the plan refusal names `--read-only-workspace`); a defaulted auto is not applied, with the shared warning. |
| Tool restrictions | No allowed/disallowed-tools flag. The existing fail-closed rule applies, including `agents.yolo.disallowedTools`. |
| System prompt | Append-as-one-flag-value: one argv element `--append-system=TEXT`. |
| Additional directories | `AdditionalDirsMode::Flag("--add-dir")`, repeatable. |
| Manifest | One `-m <admitted guest path>` on every launch and resume. |
| State | Private per-launch `.local/state/aw`, selected with `AW_STATE_DIR`, and `AW_DATA_DIR=<guest home>/.local/share/aw`, unless a launch without a profile names its own; `AW_CACHE_DIR=<guest home>/.cache/aw` is pinned. |
| Skills | Delivered at `~/.agents/skills`; repository discovery `.agents/skills`, `skills`. |
| Credentials | No credential file and no implicit `auth_env`; the `ApiKey`/`Env`/`Caller` route. |
| Host ping | `["aw", "-p"]` through `HostAgentPinger` with the aw environment policy. |
| Resume | `--resume ID` (`Separate`, `Options`, `no_auto_continue`), always the full ID. |
| Automation, history | `AutomationAdapterKind::Aw`, `HistoryIdentity::Aw`. |
| `cli_version`, ACP | `None`, `false`. |

- **Append-as-one-flag-value.** The system prompt mode emits exactly one argv
  element, `--append-system=` followed by the raw text: no replacement preamble,
  no `key=text` wrapper. Leading `-`, quotes, Unicode and newlines stay inside
  that element. The bound is on the **encoded element** (flag, `=`, text and the
  terminating NUL) and is below the Linux per-argument limit; exceeding it is a
  typed usage error (exit 2), never an OS spawn failure. Aggregate argv limits and
  the spill of an initial task over 64 KiB to `/awman/prompts/` are unchanged.
- **Hook flags are the manifest's.** `--model`, `--approval` and `--append-system`
  exist only while the manifest's hooks expose them. awman never probes the host
  or the image to find out, never omits a requested mode, project description or
  read-only notice to make a launch succeed, and forwards aw's own unknown-flag
  or configuration error unchanged.
- **Slash input.** `--message` follows aw's rules (a known `/command` runs; an
  unknown slash word followed by text is a message; a lone unknown `/word`
  fails). `-p` is plain task text. Guarded automation is task-only and rejects a
  leading `/` in its adapter.
- **Conflicts.** User agent flags that contradict the selected route (chat versus
  one-shot), resume ownership, the permission mode or awman-owned selectors go
  through the shared conflict validation. A transport is never silently changed
  and a task is never delivered twice.
- **Version ownership.** `cli_version = None`: there is no minimum-version rule,
  no `CliMajorRequirement` and no version probe for aw. The shipped template's
  version is an installation default.

### aw manifest selection and admission

Selection is parsed from argv tokens and the effective launch environment (not
substrings), with aw's own duplicate handling. For a **new session** the first
match wins:

1. `-m PATH`, `--manifest PATH`, `--manifest=PATH` in the effective agent flags,
   with the configuration scope that supplied them.
2. `AW_MANIFEST` in the effective launch environment: a path when it contains `/`
   or ends in `.toml`, otherwise a named manifest in the selected aw home.
3. `aw.toml` in the actual guest working directory (not a parent, not another
   repository).
4. `manifests/default.toml` in the selected host aw home, delivered as a private
   copy.

A positional name is never turned into `aw run NAME`. A missing explicit target
is an error, never a fall-through. A path is a **container path**: it is mapped
to its source through the launch's admitted workspace, settings and explicit
overlay mounts. A target that cannot be inspected safely through that mapping
(image-only path, unmapped absolute path, unsafe file) is refused with the path
and the remedy; it is never treated as approved. For a **resume** the recorded
manifest is used instead (see "aw profiles and resume").

With no manifest for a new session, every launch route refuses before image
preparation or agent creation (`aw_setup_missing`, exit 2), naming the places it
looked and `aw init`, and that `~/.aw` wins when it hides a manifest in
`~/.config/aw`. `ready` reports the same finding but keeps its preparation
behaviour; `ready --prepare-only` runs none of these checks.

Admission (`engine::agent::aw`) takes one bounded, no-follow snapshot of the
manifest, its sibling lock (`<stem>.lock`, or its absence), local components,
local plugin trees and process-hook config files, and produces a sealed
`AdmittedAwManifest`. Launch requires that value, so a later change of flags,
environment or overlays cannot select another manifest. Layering:

- Layer 0 (`data::aw_manifest`, `data::fs::aw_inputs`, `data::fs::agent_trust`,
  the kept-fork store): selector grammar, manifest shape, inventory, digest, review
  text and its comparison, the bounded reader, the manifest trust store, and the
  fork pairs with their names and lock.
- Layer 1 (`engine::agent::aw`): mapping, snapshot, admission, the `-m` argument,
  the read-only mounts of referenced process-config files and of the worktree's
  kept forks, and keeping new forks when a launch ends. It never prompts.
- Layer 2 (`command::commands::aw_manifest_trust`): the one review and approval
  flow, one call that inspects and reviews, used by chat, `exec prompt`, every
  workflow step and retry, `ready`, and the daemon, worker and squad launch paths.
  The check before images are built is `exec workflow`'s
  (`check_aw_before_images`); Squad calls the same one before it builds its images.

Delivery passes one `-m <absolute guest path>`; user-supplied selectors are
consumed by selection and not forwarded, and awman writes no aw approval record.
The approval rules and the store of kept forks are in `security.md` ("aw
manifests"). A kept fork is a manifest selected with `-m` at the store's guest
path; selection has no rule of its own for it.

Secret references are recognised by shape, recursively in hook config: a table of
exactly `env = "NAME"` and optionally `format`. Plugin hook config is read the same
way, and the names in `permissions.env` are added. Their **names** are compared with
the environment that will actually reach the launch after overlay resolution. An
undelivered name is a warning that distinguishes "no overlay names it" from
"selected but unset on the host"; the launch continues, and aw's AW0114 remains
the failure for a secret a running hook needs. This diagnostic evaluates nothing,
runs no component and never reads or logs a value.

### aw settings and paths

- **Active home.** `~/.aw` when it exists (also when empty), otherwise
  `~/.config/aw`. Only `manifests/` (with sibling `.lock` files and
  manifest-local components) and `plugins/` are selected, through the ordinary
  `HostSettingsSpec` selection, `agents.hostSettings` budgets and exclusions and
  the safe-copy rules. Host state, sessions, logs, trust records, plugin data and
  the compiled cache are never copied. A `~/.aw` mount is never created when the
  host has none (it would hide an XDG setup).
- **Relocated homes.** `$AW_HOME` and `$XDG_CONFIG_HOME` on the host are not
  followed; `ready` and launch diagnostics say so. Selection, diagnostics,
  preflight and the staged copy use one function, including a user exclusion
  that removes the default manifest. Host settings copies never hold
  `node_modules` or `.git`, so inspection skips those names too and hashes what
  will be delivered.
- **State.** Each launch has private writable state at `.local/state/aw`
  (`AW_STATE_DIR`); profiles use the same guest location. Cache
  (`.cache/aw`) and data (`.local/share/aw`) are pinned the same way
  (`home_env`), so a `.aw` mount cannot hide the image's warmed cache. An
  `env()` overlay naming `AW_CACHE_DIR`, a directory overlay over the state,
  configuration or cache home, or `--cache-dir` is refused. `AW_STATE_DIR`,
  `AW_DATA_DIR` and the matching flags are refused, in one place, only with a
  settings profile.
- **Guest home.** All of these paths are below the image's own HOME. Admission
  reads it from the image, or assumes the shipped template's when the image does
  not exist yet; it is read again once the image is prepared, and a difference
  repeats the review. Delivery refuses a home other than the admitted one.
- **Additional directories.** Project extra repositories and setup directories
  use `AdditionalDirsMode`. `/awman` is added once (`add_awman_dir`) when a final
  mount lies below it (mounted context, a spilled prompt, a work item, output)
  and no named directory already covers that mount. awman's automation channel
  does not count: no prompt names it. Duplicates are removed and no mount is
  added; the runtime creates `/awman` as the parent of those mounts. A manifest
  without an `{add-dir}` grant fails with aw's AW0162, which is passed through.
  Runtime read-only mounts stay read-only whatever a hook grants.
- **Not rewritten.** `aw init` adds file tools and `aw:context-system` only when
  the user accepts file access, optionally `aw:tools-manifest`, and never shell
  tools or skills. awman does not add hooks or grants; documentation shows the
  user how to add `aw:tools-shell` and `aw:skills`.
- **Edits and forks.** Changes to the private settings copy are discarded with
  the run. Repository `aw.toml`/lock edits are workspace edits and need approval
  again at the next launch or unattended step. `--fork`/`AW_FORK=true` creates a
  named manifest in the private config only at the first accepted manifest write;
  until then the session uses the original. awman keeps the new fork for the
  worktree when the session ends, and it runs only when selected with `-m`
  (`security.md`, "Kept aw forks"). In a read-only
  repository aw cannot write a lock; a missing or incomplete one is the same
  warning before the launch as elsewhere, and aw's own error stands.
- **Links.** Inspection refuses links in the aw home, as the settings copier that
  all agents share has no support for them.

### aw image

`templates/Dockerfile.aw` builds on the shared base and installs the published
static archive `aw-<version>-<x86_64|aarch64>-unknown-linux-musl.tar.gz`, verified
against a reviewed per-architecture SHA-256, with an explicit error on any other
architecture. A missing or placeholder pin stops the build before anything is
downloaded or executed; there is no rolling tag, older release or development
build fallback. As the final guest user, with `AW_CACHE_DIR=/home/awman/.cache/aw`
and `AW_DATA_DIR=/home/awman/.local/share/aw`, the build warms the five default
components, both starter models, `tools-fs`, `context-system`, `tools-manifest`,
`tools-shell` and `skills` from temporary preparation manifests with complete
reviewed pins (`aw check -m` warms a committed lock without changing it; `aw
update -m` pins and is used only when the reviewed lock is constructed), and
deletes those manifests, locks and preparation state in the same layer. The image
holds no runnable manifest, trust approval or secret. It creates `/awman` and
`~/.agents/skills` and uses a UTF-8 locale. Compiled components fit one aw version
and CPU architecture. Smoke checks prove the template, not a version policy.

### aw automation

`AutomationAdapterKind::Aw` delivers a task by bracketed paste, treats `/` as a
command shortcut and declares `NativeLifecycle::None`: aw has no awman lifecycle
channel. Status comes only from the existing OSC 7501 parser and state machine,
never from terminal prose. aw writes root records `app=aw` with `idle`,
`working`, `blocked:kind=permission|question`, `done` and `error`, and clears
with `7501;state=clear` **without** `app=aw`; records may arrive split across
reads. `-p` and `-s` write none; `AW_PROGRAM_STATUS=off`, manifest
`program_status = "off"` or `osc = "off"` suppress them (`osc = "off"` wins over
the variable).

- After work has begun, `idle`/`done` can start the configured completion
  countdown. `blocked` never counts as success and never advances a step;
  unattended blocking follows the existing timeout/failure policy. `error` and
  process exit are failures. Ctrl-C is cancellation with owned process cleanup.
- The advertised tier is best-effort terminal automation.
  `--automation=require_full` fails with `status_support_insufficient`;
  structured headless automation is unavailable. The silence fallback of ordinary
  terminal workflows is not correlated evidence for guarded automation. Both
  refusals follow from the definition and precede any automation record.
- Guarded automation accepts root states only from `app=aw`, plus the nameless
  clear, so another program in the terminal cannot ready or complete a turn. A
  completed turn is `completed_unverified`. aw writes no `idle` after `done`; the
  adapter declares `done` as ready, so a further guarded turn is admitted.
- Capability declarations separate plain exact-ID text resume (`-p --resume ID`)
  from structured headless turns, so aw's resume is truthful without claiming a
  structured or native event channel. Other adapters' declarations are unchanged.

### aw profiles and resume

`--agent-session ID --settings-profile NAME` resumes one profile-owned session
with `--resume ID` and no task replay. For a provider whose profile holds history
only (aw), a unique prefix of eight or more characters is resolved to the full ID
in the profile lookup. The retained profile holds conversation history only, and
hook state is dropped with a message; manifests and plugins are delivered fresh
from the host on every run through the ordinary host-settings selection
(`profile_settings_overlays` is definition-selected for this), inside the same
budgets, exclusions, ownership checks, cleanup and queued-job admission. The
recorded manifest is resolved through the current launch's mapping and admitted
exactly like a new session's. The retention and validation rules are in
`security.md` ("aw settings profiles").

## Projects (WI 0045)

**Revised after adversarial review.**

Named-project execution has two immutable levels: one admitted invocation snapshot and a validated
per-container launch view. The snapshot contains the authorized binding identities, frozen ordinary
configuration/provenance, setup and context identities, trusted workflow/agent definition bytes and
immutable runtime image IDs for all allowed step/leader/remediation agents. It is sealed after all
worktrees/images are prepared and persisted with versioned checkpoints/cleanup records at
`<data home>/project-runs/<project-id>/<invocation-id>/`, outside every runtime mount. Secret values
are reacquired through pinned grant/provider identities, not serialized into snapshots. Missing
snapshot/image or changed filesystem identity fails recovery; mutable tags and live setup definitions
are never re-resolved for retries. Current security restrictions may revoke/narrow execution.

Generated workflow definitions remain in the selected setup tree; authoritative named-project run
state does not. Separate invocation IDs prevent concurrent runs of the same workflow/work item from
overwriting state or sharing writable isolated checkouts. Session worktree selectors also isolate
every writable Git binding; only the primary branch/PR is chosen by that selector. Setup and teardown
entries support the same explicit bound-repo selector as agent steps, with per-repo grants; automatic
publishing stays primary-only. Writable plain directories refuse isolated runs before allocation.

The per-container view derives effective access, actual cwd (including step overrides), the mounted
repository directories (all bindings, or the subset a workflow entry selects with `repos`; see
[Workflows in a named project](#workflows-in-a-named-project-wi-0119)) and the selected agent's setup
paths from that snapshot. Mounts, system prompt,
ACP and phase containers consume that same view. Membership without a pin, or a mismatched project/run
plan, is an error. Runtime support includes foreground/background phases and immutable image launch;
arbitrary-mount capability alone is not evidence. WSP project leases fail
explicitly before allocation. Default retains existing workspace, native-plan and context behavior.

Queue admission stores a target-owned snapshot token, not a recipe to reread project config at start.
Remote tokens include target revision, metadata/binding digest, primary/subdir and setup source; the
executing daemon validates them and uses its own roots and authorization. No UI selection participates.

Resource family selection and path provenance are separate: project-mode defaults and relative
task/env/flag setup inputs use the project setup root; project-layer values keep source attribution.
Custom Dockerfiles must stay in the selected setup root. Pinned SetupRoot identity drives image
names; live editable metadata is never consulted to choose an image family. Root project config is
updated through the project store, never a second `.awman/config.json`. Existing global/builtin
artifact fallback remains available; sibling-repo setup fallback is forbidden.

Mutable frontend state uses a durable random instance-owner ID and exclusive owner lease, not a hash
of cwd or prior process state. Reconnect retains the owner; independent same-cwd instances do not share it.
Project lifecycle leases cover active sessions, runs and admitted jobs across processes. Authoritative
deletion and config mutations follow the security contract, not an in-memory session count. Revision
checks serialize cooperating awman writers, not arbitrary external filesystem editors.

Shared types/registrations and fail-closed interfaces must exist before parallel implementation steps
start. Each concrete file has one owner; required Rust struct field migrations happen in the sequential
data bootstrap. Serde defaults are not source compatibility. Context sorting belongs to the context
resolver; shared daemon/frontend contracts precede the TUI and launch consumers. Both native socket
and HTTP capability negotiation preserve old/new Default behavior without exposing named tabs as
Default. See the work item's reviewed design ownership and handoff tables for exact APIs.

### Project follow-up layering (WI 0118)

The security contracts are in [`security.md`](./security.md) (approved baseline, editor batch save,
target-issued admission, secondary publication, crash-lease reconciliation). Their placement:

| Layer | Owns |
|---|---|
| 0 `data::project` | The approval record and its baseline; the binding-diff read model (`binding_diff`); editor baseline/candidate/preview/issue/save and the action projection (`editor`); admission token, snapshot version and record (`admission`); publication selector, grant and outcome (`publication`); reconciliation evidence and verdict (`reconcile`); the prelaunch worktree record (`worktree_guard`), which also persists the private worktree adoption records. Otherwise types and pure decisions only. |
| 1 engines | Mounts and skill delivery (`OverlayEngine`), Git mechanics for publication and worktrees (`GitEngine`), publication step state (`WorkflowEngine`), labeled-container inspection as an `AgentRuntimeEngine` capability. |
| 2 `command::project` | `management` (catalogue commands), `editor`, `approval_diff`, `actions`, `selector` (`--project`), `admission`, `publication`, `lease_reconcile`, `worktree_guard`, `skills`, `authoring`. Every decision, authorization and persistence call. |
| 3 frontends | Key capture, dialogs, forms and HTTP/frame translation. A frontend shows what the action projection and previews say; it never decides availability, validates a candidate or persists a project. |

The TUI highlight and selected project are display state. A command acts on its
`Session` and a freshly authorized project pin; an editor or delete action acts on the project ID
it names, re-authorized by Layer 2 for that caller. `ProjectRequest` frames and `/v1/projects/*`
routes carry the same typed values, so CLI, TUI and API cannot diverge.

A project groups sessions and binds one or more repositories or working directories. This section
states the architecture every layer must follow; types and signatures are in the work item's
design record.

### Identity, storage and the Default project

- A project is identified by a UUID `ProjectId`. Its display name, its filesystem-safe directory
  name and its repository slugs are separate values; a label is never used as a path, and renaming
  changes none of the identifiers.
- A named project is stored at `<config home>/projects/<dir name>/config.json`, where the config
  home is the existing resolution (`AWMAN_HOME`, then `XDG_CONFIG_HOME/awman`, then `~/.awman`). The
  file uses the standard `ConfigFile` schema plus a project-only `project` section
  (`schemaVersion`, `id`, `name`, ordered `repos`, `primaryRepoId`, `setupSource`). Each binding has
  a stable ID, a unique slug, a canonical local root or a remote-source reference, and an explicit
  mount scope. Bindings may not be identical, nested, or two checkouts of one repository.
- Project files are discovered without being rewritten, and a malformed or unsupported project is
  reported on its own; it never hides other projects and is never treated as Default. Writes are
  atomic, symlink-aware and compare the file's content revision (SHA-256 of its bytes). Cooperating
  stale writers get conflicts; writable setup leases prevent awman replacement during agent edits.
- The Default project is implicit and reserved: no folder, no bindings, no config layer, no project
  context. A session, persisted record or wire payload without a project ID belongs to it.
  Everything about a Default session (single mount at `/workspace`, configuration order, image
  identity, new-tab flow) is unchanged.
- Mutable organization (open projects and their order, the selected project, session membership,
  the last selected tab per project) belongs to the owning instance and is persisted separately
  from configuration. Restoring it reconciles missing sessions and never restarts an agent.

### One setup choice

`project.setupSource` is `primaryRepo` (default) or `project`. It selects, together and only
together: Dockerfiles, base and agent images, ordinary configuration, agent definitions, workflows,
skills and generated workflow files. With `primaryRepo`, the skill folder inside the primary
repository is chosen per launched agent by the setup-source order (`skills.setupDir`, then the
agent's `repo_skill_discovery`, then `.agents/skills`; see "Skill sources and warnings").
Project setup, readiness and ordinary launches do not create `.awman/skills`; explicit
authoring creates it lazily. Existing directories and content are left intact.
Work-item configuration is independent of this choice:
defaults → global → primary repository → project → task → environment → `--set`, per leaf.
This applies to directory, template, source and provider selection (including GitHub repository
and Linear team). HTTP endpoint/credential definitions remain trusted-global-only.
Relative work-item directories and templates resolve from the primary root. An absolute path
may select the primary root or project folder; creation/editing additionally require that
the destination is writable in the admitted launch plan, independently of the setup root.
There are no per-resource setup selectors and
no other bound repository can be a source. A missing selected resource is repaired or the source is
changed explicitly; awman never falls back to another repository or to the other source.

The one exception is the shared work-item lookup of named-project commands
([Workflows in a named project](#workflows-in-a-named-project-wi-0119)): it may read another bound
repository's `workItems.source`, `workItems.dir` and `workItems.github.repository` to find the item a reference names. It reads
nothing else from that repository's configuration and never becomes a fallback for any other
resource.

- `primaryRepo`: the setup root is the invocation's primary repository, with that repository's
  normal build behavior.
- `project`: the setup root is the project folder, which is also the image build context.
  `Dockerfile.dev` and `.awman/Dockerfile.<agent>` are relative to it and its ignore rules apply.
  Repository code reaches containers only through runtime mounts. The build context is never the
  awman home, the projects directory or a common parent of repositories. Project-owned images have
  their own identity (`awman-project-<dir name>-<id prefix>[-<agent component>]`, see
  [Agent image references](#agent-image-references)), distinct from repository
  images and from other projects. awman writes no setup file, link or placeholder into a bound
  repository.
- **Approved source and effective recipe.** For a custom agent these are two things. The
  *approved source* is the definition and, when it sets `image.dockerfile`, the companion
  Dockerfile beside it: wherever the definition lives (the global definition directory or the
  setup root's `.awman/agents/`), read no-follow, covered by the approval hash and revalidated
  when the recipe is rendered. The *effective recipe* is the file the image is built from:
  always `<setup root>/.awman/Dockerfile.<agent>`, whether awman generated it from install
  steps, derived it from the approved companion, or the user maintains it by hand. With
  project-owned setup its guest path is `/awman/project/.awman/Dockerfile.<agent>`, and that is
  the only agent recipe path a launch plan, launch view or prompt ever carries. A companion's
  location never has to be inside the setup root, is never a mount source, and never decides
  whether a launch is admitted: an approved global agent works with either setup source. The
  global definition directory is never mounted and its host path is never rendered into a
  prompt.
- Changing the primary or adding a repository never changes a saved `project` choice or its build
  context. `primaryRepo` follows the primary selected for each new invocation.
- Project-owned setup is created and refreshed with the shared `init` flow (bootstrap image from
  the template, optional Dockerfile refresh agent, rebuild) parameterized by the setup root and the
  project's launch plan. The refresh agent is offered at creation, is never started implicitly by
  an unattended caller, and its launch, audit and rebuild failures are reported separately.
- Refresh and ordinary stdio `exec prompt` sessions share credential resolution,
  runtime option building, terminal binding, and one engine execution lifecycle.
  That lifecycle owns launch, status subscription, waiting, cancellation (stop,
  removal and reaping), output draining and terminal release. Refresh supplies
  its setup prompt and restricted workspace plan, then rebuilds only after a
  successful session; it must not maintain a separate agent runner. ACP and
  durable automation retain their protocol-specific lifecycles.

### Configuration precedence

Lowest to highest:

| Session | Order |
|---|---|
| Default project | built-in defaults → global → repo → task → environment → `--set` |
| Named project, `primaryRepo` | built-in defaults → global → project → primary repo → task → environment → `--set` |
| Named project, `project` | built-in defaults → global → project → task → environment → `--set` |
| Work-item settings in either named-project setup | built-in defaults → global → primary repo → project → task → environment → `--set` |

- Null/reset, whole-map replacement and additive overlay/guidance semantics are unchanged; the
  project file participates like any file layer and appears in provenance as `project`.
  A named map is replaced as a whole by a higher file layer unless the catalogue registers it as
  a per-entry map (`tui.integrations`, `agents.hostSettings.overrides`): those merge by entry
  name and, inside an entry, setting by setting, each with its own provenance.
- Only the primary repository contributes ordinary repo settings and artifacts; sibling repositories
  are never merged.
- [Workspace exclusions](#workspace-exclusions) use a separate additive order
  per mount, global → owning repository → project → environment → `--set`.
- The checkout naming settings (`worktree.naming.prefix`, `prefixSeparator`, `partSeparator`) are
  ordinary settings and follow the first three rows, each leaf independently: a layer may override
  only a separator and inherit the prefix. With project-owned setup the project file therefore
  supplies them and the primary repository's values are not read. The one resulting policy is pinned
  and used for every bound repository. A project setting may configure the prefix; the project's own
  label, directory name or ID is never a name component.
- The project layer has repository-level trust. It cannot hold global-only keys and cannot widen any
  narrowing-only policy. The narrowing-only policies of **every** mounted repository (and of the
  project layer) are applied in both setup modes; a combination that cannot be satisfied fails
  preflight instead of being bypassed by the choice of primary or setup source.
- The `project` section is metadata, not an effective setting. It is accepted only in a project
  file and cannot come from a global, repo or task file, the environment or `--set`.
- Workspace exclusions resolve against each actual workspace mount. Other path-valued
  settings resolve against the directory of the layer that supplied them, except
  `workItems` paths and `skills.setupDir`, whose relative paths always use the primary root.
  `skills.setupDir` is ignored with project-owned setup. Work-item project settings
  override the primary setting in both setup modes; task, environment and `--set` retain
  their higher precedence. Diagnostics name the supplying layer.

### Pin, launch plan, mounts and prompt

- A session belongs to exactly one project for its lifetime. At the start of every command
  invocation the command layer pins the project: ID, config revision, authorized bindings, setup
  source and root, primary and context identity. The pin is immutable for that invocation; edits to
  project files affect only later invocations.
- From the pin, command-layer preflight resolves one immutable launch plan (the resolved project
  workspace): each binding's exact host checkout or worktree, its container destination
  `/workspace/repos/<slug>` (also for single-repository projects), its permissions, the primary
  working directory, and, in project-owned mode, the project folder mounted at `/awman/project`.
  `/workspace` itself is only a namespace in a named project; no host directory is mounted there.
- The same plan object is passed to every container of the invocation: chat, prompt execution,
  shells, ACP sessions, workflow setup/teardown containers, static steps, dynamic leaders, generated
  and retried steps, resumed containers, queued jobs and squad runs. Workflows persist it with their
  state and re-verify it before reuse. Nothing reads the project selected in a UI at execution time.
  A workflow entry that names `repos` launches with a *narrowed view* of that same plan: the same
  checkouts, authorities and identities, fewer mounts. Narrowing never resolves a second plan.
- The engine derives the mounts **and** a mandatory system-prompt project section from that one
  plan, so they cannot disagree. The section names the project, primary, current directory, every
  repository's container path and access mode, the setup source and, in project-owned mode, the
  actual setup paths and whether they are writable. It is composed with, never instead of, the
  existing global, repo, workflow and custom sections. A named-project launch whose agent cannot
  receive it, or cannot reach every required directory, fails preflight.
- The section's values are bounded JSON string literals (escaped, with control and
  formatting characters refused). Each bound admits every value its own validation accepts,
  so a project that could be created can always be described: the project name is bounded at
  256 UTF-8 bytes (64 characters of up to four bytes, the creation limit), identifiers and
  slugs at 128 bytes, guest paths at 512 bytes. In project-owned mode `agentDockerfile` is the
  effective recipe's guest path, `/awman/project/.awman/Dockerfile.<agent>`, for built-in and
  custom agents alike; it never names a companion source.
- **Custom-agent eligibility.** `workspace.projects` (default `true`, also
  when `[workspace]` is omitted) is the only named-project opt-out for a custom
  agent. `false` refuses every named-project launch before preparation
  (`agent_projects_disabled`, exit 2, HTTP 409), including single-repository
  projects and setup audits and `on_failure` agents; Default sessions are
  unaffected. `workspace.additional_dirs` only says how the CLI learns about the
  other mounted directories: `flag` passes the declared flag once per
  directory, `unrestricted` and an omitted or legacy `unsupported` pass nothing
  (the repositories are mounted and the agent reads them). A custom ACP agent
  receives the roots as the session's `cwd` and `additionalDirectories`.
  First-party adapters keep their own `additional_dirs` support.
- A session in a named project that reaches the engine without a plan is refused. A runtime that
  cannot mount the complete selected set refuses the launch before any
  agent starts; awman never drops a repository on its own and no common ancestor is mounted. Only
  an explicit workflow `repos` selection reduces the set.
- Worktree-isolated runs create one worktree per writable Git binding at the same slug path and
  refuse writable non-Git bindings before any step. Automatic merge, push and pull-request behavior
  stays scoped to the primary repository; retained secondary changes are reported with their
  locations. No cross-repository transaction is implied. The full lifecycle is in
  [Workflows in a named project](#workflows-in-a-named-project-wi-0119).
- Remote and queued execution carries a project reference plus a target-owned admission/snapshot token. The executing daemon resolves
  its own stored project with that ID under its own authorization; a client path is never a mount
  source. Pulled work-server leases do not carry projects yet and are refused explicitly.

### Workflows in a named project (WI 0119)

This section is normative for `exec workflow` (static and `--dynamic`) in a named project. Chat,
`exec prompt`, `new`/`edit` and every Default-project command keep the single effective work-item
source and the full mount set described above.

#### Work-item resolution

A **work-item source** is one place a reference can be looked up, with a label shown to the user:

| Setup source | Sources, in display order |
|---|---|
| `primaryRepo` | the effective source (label: primary slug when rooted there, otherwise `project`); then every other binding (label: its slug) |
| `project` | the project source (label: `project`), using the session's effective configuration with local files confined to the primary root or an explicitly selected project folder; then **every** binding including the primary (label: its slug) |

The first source of each row is the *effective source*: exactly what single-source resolution
uses. `project:` selects this effective source in either setup mode. A primary alias shares
the effective settings when the local root is the primary. Other bindings contribute only
their own work-item selection settings over global defaults (repository-level trust; HTTP
providers and tracker credentials still come from trusted global configuration and the process
environment). No other key of a sibling repository is read, merged or reported.

When the project source selects a directory inside the primary, the primary source uses that
same resolved directory (including the project override). The same local file found through
both labels is one candidate, not an ambiguous choice. Other bindings keep their own directories.
Repository-scoped paths always resolve relative to the named binding root, even when the
effective directory selects the project folder. Scoped HTTP/Linear references validate the
source's configured provider; scoped GitHub references validate its issue repository.
All work-item commands share discovery, including scoped references; only workflows offer
prerequisite choices. Other commands require an explicit reference when discovery is ambiguous.

All workflow input ambiguity is handled by the prerequisite frontend before allocation:
multiple local/remote items, incomplete source discovery, tied HTTP providers, or several matching workflow files.
Incomplete discovery with known matches requires an explicit choice with the unavailable
sources shown; it never silently selects a partial result. With no verified match, errors name
the failed sources and how to repair or scope the request. A check-only or unattended run
prints actionable exact choices and refuses unresolved input. Choice lists are paginated.
Relative workflow names inspect both the invoking directory and selected setup/library;
distinct matches require a choice. Absolute paths and explicit `./` paths select one file.

| Reference | Sources consulted | Source config and trust | Root and containment | Origin shown | Missing / error |
|---|---|---|---|---|---|
| bare `42` | every source, each with **its own** configured kind (`local`, `github`, `http:<name>`); a `linear` source does not take a bare number and is not applicable | effective config for the effective source; `workItems.*` of the binding's repository file otherwise | local: files under that source's `workItems.dir`, confined to the binding root (or the project folder). GitHub: that binding's `origin`; the project source uses the primary's `origin` | source label, kind, identity, title | no candidate → not found (exit 4) naming every source consulted; a lookup failure → error, never "absent" |
| `#42`, `github:42` | every Git binding with a GitHub `origin` (kind fixed, repository not fixed) | the binding's `origin` only; no repository config is read | none on disk; identity is the canonical issue URL | label(s), `owner/repo#42`, title | a binding without a GitHub `origin` is not applicable; none applicable → the existing no-GitHub-origin error |
| `local:42` | every source, kind fixed to local | each source's `workItems.dir` | as bare local | label, relative path, title | as bare |
| local path | exactly that file; a relative path resolves against the invoking working directory | none | the canonical file must lie inside the effective local root or inside one bound repository root; that root confines the read | owning label, relative path | outside every root, a symlink, a non-regular or oversized file → error (exit 2); missing → exit 4 |
| `owner/repo#42`, GitHub issue URL | that exact issue, even when its repository is a secondary binding or not bound | provider only | none | canonical URL, plus the labels of bindings whose `origin` is that repository | not found or a provider error is final; no other source is tried |
| `http:<name>:<id>`, provider URL, `linear:…` | that exact provider item | trusted global provider definition | provider base URL | redacted URL | as for single-source resolution |
| `repo:<slug>:<ref>` | only that binding; `<ref>` is any form above | that binding's source | that binding's root | label, identity | unknown slug → error listing the bound slugs |
| `project:<ref>` | only the effective project source, in either setup mode | effective config | primary root or explicitly selected project folder | source label, identity | requires a named project |
| inline / API `work_item`, pulled lease body | none; the supplied content is the item | caller | private staged file | `inline work item` | cannot be combined with a reference |

Rules:

- **Candidates.** Each match is a candidate: source label(s), source kind, stable identity
  (relative path, `owner/repo#N`, provider id) and sanitized single-line title, plus the explicit
  reference that selects it again. Several local files with one number in one source are separate
  candidates. Identical canonical remote items found through several sources are **one** candidate
  that lists every label that found it. Candidate lists never contain work-item bodies, URL
  credentials, queries or fragments.
- **Explicit beats lookup.** A reference that names one exact item (repository-qualified GitHub
  form, provider form, path, `repo:`/`project:` scope) is resolved directly; no other source is
  inspected.
- **One candidate** is selected automatically only when every consulted source was verified; its origin is shown before launch.
- **Several candidates** are decided in the workflow prerequisite review, whose first stage is the
  work item: an interactive owner sees the candidate list and chooses one; a non-interactive run
  (headless, API, queue, `--check-prerequisites`) fails with an ambiguity error (exit 2) that
  lists every candidate and its selecting reference. There is no first-repository winner and no
  preference for the primary or the effective source.
- **Lookup failures are not absence.** A provider "not found" may also mean no access.
  If any consulted source is unverified, show its failure and require explicit prerequisite
  selection of a known match. Without a known match or an interactive choice, fail with
  actionable source diagnostics. Scoping the reference avoids consulting unrelated sources.
- **HTTP URL ties.** A workflow asks which trusted provider owns a tied URL before fetching.
  `http:<name>:<URL>` explicitly selects that provider and retains its base-URL validation.
- **Before side effects.** Discovery and selection only read files and query providers. They
  finish before the rest of the prerequisite review and before worktree planning, image
  preparation, setup or any agent, in static and dynamic workflows alike.
- **Freeze.** The chosen item (identity, title, content and content hash) is frozen at selection.
  Template expansion, worktree naming, the dynamic leader and every step use the frozen item. In a
  named-project workflow agents read it from a private read-only copy at
  `/awman/work-items/<key>.md` in every container, independent of each step's mounts; the original
  file stays wherever its repository is mounted.
- **Identity.** An item from the effective source keeps the existing key and source id (`0042`,
  `local:<relative path>`, `remote-<hash>`). A local item from another binding is keyed
  `local-<hash of binding id and relative path>` with source id `local:@<slug>/<relative path>`, so
  equal numbers in different repositories never share state, a worktree or a branch. Key and
  source id are stored with workflow state and verified on resume; the origin label is shown at
  launch, on resume and in the run summary.

#### Per-entry repository effects

`repo` on an agent, setup or teardown entry selects the entry's working directory **and** the Git
repository its Git action targets. Absent, both are the primary. `repo` alone is not an access
restriction: every mounted repository stays reachable; only `repos` (below) removes one.

| Entry | Effect |
|---|---|
| agent step, `on_failure` agent | starts in the selected repository; may change any repository its view mounts read-write |
| `run_shell`, `run_script` | run in the selected repository; a script path is relative to it |
| `checkout_create_branch`, `clone_repo` | act in the selected repository's checkout |
| `commit_changes` | stages and commits in the selected repository only (`add_all` stages that working directory's tree); nothing staged is success, so commits an agent already made still reach a later push |
| setup `pull_branch`, `poll_ci`; teardown `poll_ci` | primary only; a secondary selector is refused at preflight |
| `push_branch`, `create_pull_request` | primary: ordinary workflow grants. Secondary: admitted only with that entry's own `publication` block; without one the workflow is refused at preflight |

- Automatic merge, push, pull-request and CI behaviour is primary-only, whatever the agents
  changed. A run ends with one line per bound repository: published (branch, head, pull request),
  retained (path, branch, uncommitted changes and/or new commits), or unchanged and removed.
  Nothing in the output claims a cross-repository transaction.
- Explicit secondary publication (see [`security.md`](./security.md)): one entry names one binding
  and one HTTPS remote and receives one per-binding credential after the owner's consent for this
  run. Entries run in teardown order and each records its own outcome (`not requested`, `pushed`,
  `pull request`, `denied`, `failed`) in workflow state. A failed or denied entry stops later
  entries only through its own `abort_on_failure`; a pull-request entry never pushes on its own
  behalf, so one that follows a failed push fails and is reported as such. No entry pushes a
  repository it does not name, and a published secondary keeps its checkout.
- Cancellation cleanup receives no grants and runs no publishing entry for any repository.

#### Worktree lifecycle per binding

A writable isolated run (`--worktree`, or the worktree implied by `--yolo`, `--auto` or
`--dynamic`) prepares one worktree for **every** bound Git repository and refuses a writable
plain-directory binding before anything is created. Per-step `repos` selections do not change
this: a binding no step mounts still gets its worktree, so the run's checkout map and resume
identity do not depend on the workflow's steps.

- **Naming.** Every binding is suggested the same readable name of
  [Repository checkout naming](#repository-checkout-naming), generated with the invocation's pinned
  policy, under that binding's own repository key. The project's label, directory name and ID are
  not part of it, in either setup mode; separate repository-key parents and allocation records
  isolate projects that share a repository. The suggestion uses one collision ordinal that is free
  in every participating binding. The user may accept the set or change any binding's branch or
  worktree independently in the initial review; the accepted value of each binding is what is
  allocated and recorded.
- **Run lease.** Planning (`ProjectWorktreePlan`) has no side effects; the run lease, which
  refuses a second invocation of the same run (`workflow_run_in_progress`), is taken after
  admission, the naming review and prerequisite remediation, and before anything is created,
  resumed, adopted or discarded.
- **Order and base.** The plan is made for all bindings before any is created. The primary is
  prepared first (with its existing questions), then the secondaries in binding order, each from
  its own repository's `HEAD`. The base commit of every checkout is recorded.
- **Dirty sources.** Workflow prerequisites inspect every bound source checkout in binding order,
  including the primary, before creating any worktree. Each dirty repository gets its own
  repository-labelled choice: commit first, use the last commit without the uncommitted files,
  or abort. Headless frontends apply their existing dirty-source policy per repository.
  Cancellation stops before any worktree is allocated. Resumed worktrees retain their contents;
  committing source changes does not copy them into an existing worktree.
- **Collisions.** A branch or worktree path that this run's owner has no allocation record for
  belongs to someone else, in the primary or any secondary. It is never used, attached to, reset
  or deleted: an interactive run shows the conflict and a free suffixed suggestion in the naming
  review, and an unattended run takes the next ordinal that is free in every binding. A conflict
  found during creation removes only the unchanged resources this attempt created, reports what
  it kept, and then returns to the review (interactive) or retries within the fixed bound
  (unattended).
- **Reuse and resume.** A run resumes through its recorded allocations, not through a name match:
  each binding's recorded branch and path, re-verified against their recorded identity.
  Secondaries are reused only together with a reused primary. A recorded branch whose worktree
  was removed is checked out again at its recorded path; it is never deleted by rollback or
  finalization unless this attempt created it. Title, identifier, project-label and configuration
  changes do not move a recorded allocation.
- **Recreation.** The explicit recreate policy or Recreate answer applies to the entire
  run's existing checkout set. Under the run lease, verify every checkout's repository
  ownership and expected run branch before deleting any checkout or branch. A foreign,
  symlinked, switched or locked checkout refuses the whole operation. Discard the verified
  worktrees and their branches, then create fresh checkouts from each source repository's
  HEAD. Missing secondary checkouts are allocated normally; a pre-existing branch without
  a checkout retains the collision policy above. Explicit recreation also handles remaining
  secondaries when the primary was removed. Source-status cancellation precedes deletion.
- **Rollback.** If preparation fails part-way, or the launch fails or is cancelled before the
  first container, awman removes only worktrees this attempt created that are clean, at their
  creation commit and unused, deletes a branch only if this attempt created it and it has not
  moved, and names everything it kept.
- **Finalization.** The primary keeps its merge/push/PR finalization. A secondary this run created
  and left unchanged is removed; any other is retained and reported with path, branch and state. A
  secondary named by an explicit publication entry is always retained.
- **One map.** Static steps, the dynamic leader and its generated steps, retries, `on_failure`
  agents, setup/teardown containers and cancellation cleanup all use the one pinned checkout map
  of the invocation, including each binding's recorded branch. Concurrent runs of one workflow
  have distinct invocation IDs and never share a writable checkout: a second invocation of the
  same owner is refused by the run lease, and a different owner with the same readable inputs is
  allocated its own suffixed names.

#### Per-step repository mounts (`repos`)

Agent, setup and teardown entries accept `repos`, a list of bound slugs to mount for that entry
(TOML and YAML). Omitted, the entry mounts **all** bound repositories, as before. The dynamic
leader always uses the full set; a workflow it generates may use `repos`.

- **Validation** runs with the `repo` checks, before prerequisites, worktrees or any container: an
  empty list, a duplicate, an unknown slug, any `repos` in a Default session, and a working
  directory outside the set (the `repo` value, or the primary when `repo` is absent) are errors.
- **One view.** Layer 0 narrows the invocation plan to the selected bindings and the entry's
  working directory. Mounts, workspace exclusions, auxiliary Git directories, the read-only
  policy, the prompt's repository list, `context(repo)` mounts and the working directory all come from that one
  narrowed view; nothing else may add a repository mount. A read-only step narrows every
  repository it mounts. An omitted repository has no workspace mount, no Git metadata mount and no
  `/awman/context/repos/<slug>` mount (for the primary, no `/awman/context/repo`), and any other
  mount whose host path overlaps its checkout, source root or Git directory is refused.
- **Unchanged by narrowing:** the pin, the authorization and identity checks of **every** binding
  before each runtime create, the setup mount, project context, leases, the worktree lifecycle and
  publication targets. A publishing entry's target is its working-directory repository and is
  therefore always mounted.
- **Persistence.** `repos` is part of the workflow definition that is hashed into workflow state
  and stored in the cancellation-cleanup record, so retries, `on_failure` agents, resumed runs and
  cleanup containers use the entry's set, and a definition whose sets changed is not resumed as
  the same run.

### Project context

`context(project)` is a persistent context scope beside `context(repo)`, stored at
`<context home>/project/<project id>/` and mounted at `/awman/context/project`. It is resolved from
the invocation's pinned project ID, is separate from the `/awman/project` setup mount, and is an
error outside a named project. Context order is global → project → repo → workflow. In a named
project `context(repo)` also mounts each secondary repository's context at
`/awman/context/repos/<slug>`; the primary's stays at `/awman/context/repo`.

### Frontends

Project grouping is a projection over the flat session/tab list supplied by Layer 2; frontends
never store authoritative project data and never group by vector index. All sessions keep being
ticked while another project is selected. The TUI presents these operations
with its controls (see [`../uxui/cli.md`](../uxui/cli.md)).

The projection also carries the **Squad entry** (WI 0180): an entry of its own
kind, always present, with no `ProjectId`, no repositories and no management
actions, listing the tab ids of the daemon-held Squad tab set. It is distinct
from Default and from named projects; frontends never infer it from a project
id or a position, Ctrl+P cycling excludes it, and project operations refuse it.

## Squad tab set, shared run path and attachment (WI 0180)

Squad is a daemon feature whose running tasks are ordinary workflow tabs held
by the daemon. This section is the contract for where that state lives, how
frontends share it, who may change it, and which code may know about Squad.
The user-facing behaviour is in [`../uxui/cli.md`](../uxui/cli.md) ("Squad in
the TUI", "Attaching to a running workflow", "Detach and abort").

### One code path

A Squad task tab and an `exec workflow` tab are displayed, controlled and run
by the same code: one `ExecWorkflowCommand` run, the same
`InstanceCommandFrontend` and per-command frontend impls
(`instance/per_command/{exec_workflow,workflow_frontend}.rs`), the same
instance feeds, snapshot/delta and terminal replay, the same TUI tab,
container-slot, presenter, countdown, Workflow Control Board, dialog and
key-handler code, and the same close and cancel flow.

- Squad-specific facts enter that path only as **data supplied when the run
  starts**: the container identity and labels, the durable context directory,
  pinned images, the stored prerequisite policy and scope, the leader prompt,
  the pre-set answers, and the request to close the tab when the run ends.
  They are neutral inputs of the shared path. The shared path has no `if
  squad` branch, no Squad-named type or option, and no Squad-only module.
- **The leader and its verdict.** A Squad task's leader runs through the same
  leader drive as a dynamic `exec workflow` run (`drive_leader_agent` and the
  shared `WorkflowRepairLoop`). The shared drive has one generic, optional
  capability, the **leader verdict gate**, off by default. With the gate on,
  the first leader attempt must leave a verdict; "do not run" ends the run as
  an ordinary successful finished run whose outcome carries the verdict and
  the leader's reason, and "run" continues into the generated workflow in the
  same run. With the gate off no verdict is read. Squad switches the gate on
  and maps a "do not run" outcome to the task store's `not triggered`; no
  Squad result type exists in the shared path.
- **Pre-set answers.** Questions are answered from start-of-run data by the
  one Layer 2 answer-profile mechanism (`command::headless`), consulted by the
  shared frontend before it would ask. There is no Squad frontend.
- **The only Squad-specific code** outside the shared tab/run path is:
  1. the Squad sidebar entry and its selection;
  2. the dashboard (task grid, detail, history and the task creation and
     editing UI) and its keys;
  3. task storage and scheduling;
  4. switching on the verdict gate and supplying the Squad leader prompt;
  5. the daemon-held owner of the Squad tab set and its lifetime;
  6. Squad's own commands and API routes;
  7. the start-of-run code that turns a task into the neutral inputs above.

  Anything else that remains Squad-specific is listed under "Decisions for
  review" in the change that keeps it, with the reason sharing was impossible.
- **Enforcement.** A registered architecture test lists the shared modules and
  fails when one references a Squad-specific type, module or identifier, when
  a Squad-specific module appears outside the list above, or when the verdict
  gate is not in the shared drive under a neutral name. A registered
  behavioural parity test runs one deterministic dynamic workflow as `exec
  workflow` and as a Squad task and requires equal snapshots, deltas, slot
  events, presentation frames, countdowns, board availability and control
  routing, apart from the declared start-of-run data and the verdict step, and
  the same frontend type.

### The daemon-held Squad tab set

After admission and before image preparation, each Squad evaluation reads
the health of its managed credentials. An unreadable leader credential
fails the run. Warn and omit unavailable optional agents from the offered
pool. Expiry alone does not remove an agent because the existing live
monitor and workflow step guard can refresh it. This read never pings.

- **Owner.** The Squad tab set is one **resident instance** on the daemon's
  `EngineInstanceHost`: an ordinary instance (the same `EngineInstance`, tab
  relays, sessions, feeds, pending dialogs, pump and broadcast) with a
  lifecycle that has no primary frontend. It is not a second host and not a
  second tab model. Its id is discoverable from the squad status route and the
  instance list.
- **Lifetime.** The resident instance is created when the daemon's squad
  feature starts and ends only when that feature stops or the daemon shuts
  down. No frontend connecting, quitting, disconnecting or timing out creates,
  ends or cancels it or any run in it; a `Quit` frame and `instances.delete`
  are refused for it. Closing its last task tab does not end it: the dashboard
  tab is always present and cannot be closed.
- **Squad and the engine feature.** The instance host object always exists in
  the daemon. The engine feature governs only ordinary (primary-owned)
  instances: its `enabled`, `allowEphemeral`, `idleTimeout`, drain and stop do
  not create, drain or end the resident instance, and the resident instance's
  frontends, tabs and runs do not count as engine activity or keep an
  ephemeral engine alive. Frontend attachment to the resident instance is
  admitted whenever the squad feature is running, whatever the engine
  feature's state. Squad runs take permits from the squad share of the shared
  executor, never the engine share.
- **Tabs.** The dashboard is the first tab and is flagged non-closable in the
  snapshot; every close route asks one Layer 0 rule and receives one refusal.
  When the scheduler admits a run, the owner opens a tab and session for it
  before the leader starts and runs the task's one `ExecWorkflowCommand` as
  that tab's command with an `InstanceCommandFrontend`, so the leader and the
  generated workflow publish presentation, container slots, terminals,
  countdowns and dialogs through the feeds an `exec workflow` tab uses. Per-run
  log files are kept, written from the same terminal output. The run↔tab
  identity (task, run id, tab id, session id) is Layer 0 data; every lookup is
  by run id, so a later run of the same task is never mistaken for an earlier
  one.
- **Ending.** When the run's command finishes (completed, failed, cancelled or
  not triggered) the owner starts the tab's close grace, a daemon-driven
  countdown published in the tab's snapshot, and closes the tab when it
  expires. There is one countdown driver, in the daemon. Closing a running
  task's tab cancels the tab's command through the same `close_tab` path as
  any tab; the scheduler's run cancellation is the same token, so `squad
  cancel`, the cancel route and a tab close are one action. A cancelled command
  is given a bounded time to stop by the normal workflow policy before the
  scheduler's container sweep.
- **Always interactive.** Every Squad run uses PTY terminals of
  `daemon.terminal.{cols,rows}`. Squad interaction reads no configuration.
  On Windows the engine answers ConPTY's initial cursor-inheritance query
  for its fresh terminal itself, so startup never depends on a viewer. Only
  that initial query is consumed; subsequent terminal output is unchanged.
- **Daemon loss.** The tab set is memory only. After a daemon restart the
  scheduler reconciles orphaned runs as before and the new resident instance
  starts with the dashboard alone; frontends are told the old instance ended
  and never show its tabs as live.

### Multi-frontend synchronization

- Every TUI attaches to the resident instance as an additional (secondary)
  frontend over the existing `awman.frontend.v1` protocol, whichever backend
  its own projects use. A builtin-backend TUI holds its local instance for its
  projects and this one daemon connection for Squad only.
- The engine is the only author of shared state. A frontend receives a
  snapshot on attach and reconnect and ordered deltas after it; a sequence gap
  or lag re-synchronizes from a snapshot. Tabs opened by the engine are
  delivered to every frontend, with their current workflow view, slots,
  countdown, pending dialogs and terminal replay. A frontend never
  reconstructs shared state from its own history.
- Focus, the selected project, scroll position and window maximize/minimize
  are per frontend. Everything else in a Squad tab is shared.
- **At most once.** A mutating request names what it acts on: the dialog id
  for an answer, the countdown generation for a dismissal, the board/launch
  for a workflow request, the tab id for a close. The engine applies the first
  valid request and answers every later or stale one with a typed refusal
  (`already_answered`, `stale`, `unknown_tab`), which the sender shows; the
  result reaches every frontend as a delta. A request whose delivery is
  uncertain after a reconnect is never retransmitted automatically.
- The dashboard's task and run data stays in the task store, read through the
  `/v1/squad/*` routes; the instance snapshot carries a revision that changes
  whenever that data changes, so every frontend refreshes at the same point
  instead of on its own timer.

### Authority

Three authorities are separate, and holding one never implies another.

| Authority | Grants | Held by |
|---|---|---|
| View | the snapshot, deltas, workflow state, board contents and terminal output (filtered and redacted as today) | every admitted frontend or viewer within its `ViewScope` |
| Workflow control | dialog answers, board choices, countdown dismissal, cancel, submit, tab open/close | a frontend admitted with control access: the local owner's frontends; never a read-only viewer, and an API key only where today's rules already allow it |
| Terminal input | keystrokes and resize of one terminal | the one holder of that terminal's grant in the terminal hub, taken and released through the existing grant protocol |

- Control access is decided once, at admission, from the caller's principal,
  the requested access and the view scope, by a pure Layer 2 rule; each
  mutating frame is checked against it before it reaches a tab. A refusal is a
  typed error shown to the sender and changes nothing.
- Existing observer restrictions stay: a secondary frontend cannot perform
  project operations or open project tabs, and a tab-scoped view can act only
  on its tab. Only the primary frontend can quit an ordinary instance.
  Quitting a standalone secondary view releases that frontend's connection.
  The resident instance adds one rule: no frontend can end it.
- Terminal input and resize are never granted by control access, and a
  read-only viewer is never offered the terminal grant. No second terminal
  ownership mechanism exists.

### Generic attachment

- Attachment resolves a target (terminal, command or task) to a **pinned run**
  and its **execution owner**, then subscribes to the owner's authoritative
  presentation and control interface. A Squad task is one resolver; the rest
  is shared with every other workflow.
- The owner interface is the instance frontend protocol with a tab-scoped
  view. A workflow that runs in an instance tab on the daemon (a
  daemon-backend TUI tab, a relayed CLI command, a Squad task tab) is attached
  as a tab-scoped secondary frontend and so receives the same snapshot,
  deltas, dialogs, countdown and terminals as the producing tab. A command the
  daemon runs outside an instance (API, queue and worker commands) publishes
  the same tab-shaped state through the same relay types under its command id;
  no parallel protocol is added. An owner that has no listener (a
  builtin-backend TUI or a local CLI process) is unreachable and fails with a
  typed error; attachment never falls back to discovering containers.
- A viewer has its own cancellation token, subscriptions, slot bridges and
  dialog channels. Detaching cancels and joins only those, within a bound that
  holds when the transport is unavailable, releases the viewer's grants at
  once, and ignores late viewer events. Producer cancellation is a separate
  token reached only by an explicit abort/cancel with control authority.
- The Squad-specific follower, attach session and viewer state are removed;
  `squad attach` is an alias that resolves a task to its current run.

## Squad task editor (WI 0150)

Creating and editing a Squad task in the TUI uses one sectioned editor over a
typed baseline/candidate/preview/save operation. The user-facing behaviour is
in [`../uxui/cli.md`](../uxui/cli.md) ("Squad task editor").

### Entry and layering

- The only entries are the catalogue actions `FrontendAction::NewSquadTask`
  (`squad add --interview`) and `FrontendAction::EditSquadTask`
  (`squad edit <task id> --interview`), dispatched through `Dispatch`. A
  frontend that reports `SquadCommandFrontend::supports_task_editor()` gets the
  editor; the CLI keeps the sequential interview. Scripted flags and the
  `/v1/squad/tasks` routes are unchanged.
- The editor is a command-driven conversation, like `config show` and the
  naming editor: Layer 2 sends a `TaskEditorView`
  (`DialogRequest::SquadTaskEditor`), the frontend answers with a
  `TaskEditorAction` (preview, decide prerequisites, save, reconcile, close),
  and Layer 2 answers with the next view. The frontend holds the draft and
  renders; it never validates, never calls a gateway and never persists.
- Layer 0 (`src/data/squad_task_editor.rs`) owns the wire types, the
  definition revision and the task-store journal. Layer 2
  (`src/command/commands/squad/{definition,editor}.rs`, `TaskGateway`) owns
  resolution, validation, the pending-change diff, approvals and the save.
  `TaskGateway::editor_open/preview/save/reconcile` have a daemon-local and an
  HTTP implementation (`POST /v1/squad/task-editor/{open,preview,save,reconcile}`).
  The routes are owner-only, like `GET /v1/config`: a baseline shows the operator's
  own configuration (global overlays, leader and pool).

### Candidate semantics

- A candidate is the whole draft plus the revision it was opened from. Each
  field is `Keep` or `Set`; a task override (leader agent, leader model, the
  agent pool) is `Keep`, `Inherit` (clear to the inherited value) or `Set`.
  `Keep` writes nothing: saving one field never turns an inherited value into
  an explicit one. The pool is inherited whole or owned whole. Overlay order is
  the candidate's.
- Name, workspace and mount scope are part of a candidate only at creation.
  On an existing task they are read-only, because they are captured once and
  define the task's identity and isolation; a candidate that carries them is
  refused.
- Creating a task with a custom workspace needs an explicit approval, bound to
  the canonical path, when that path is a parent of the caller's directory and
  when it is not a repository root. The approval is checked on the calling
  side at preview and again at save, where the confirmation is asked today.
  The mount-scope rules of task creation are unchanged.

### Definition revision

The revision is a digest of the task's definition columns (id, name,
description, effective root, mount scope, overlays, interval, leader agent and
model, prerequisite policy) and the bytes of the task's own `config.json`
(or its absence). Status, backoff, trigger requests, timestamps and runs are
not part of it, so pausing, triggering or running a task never conflicts with
an open editor. A change to the definition or to the task file, by awman or by
hand, does.

### Coherent save

Every definition change (editor save, `squad add`, `squad edit`, `squad
remove`) runs in one critical section under the task store's definition lock;
the scheduler takes the same lock to read a task's row and task file.

1. Roll back any interrupted save recorded in the journal.
2. Compare the current revision with the candidate's opening revision. A
   difference is `Conflict` (with a fresh baseline); a missing task is
   `Deleted`. Nothing is written, and an edit can never create a task.
3. Validate the whole resulting definition. Any issue is `Refused`. Agent
   Dockerfiles are checked for the agents the save sets, not for a pool or
   leader an edit leaves inherited.
4. If the task file changes, record its prior content in the journal, then
   write the new file. Only `workflows.dynamic.agentsToModels` is replaced or
   removed; other keys in the file are preserved. A new task starts from
   an empty file: it never takes settings that a removed task of the same name
   left behind.
5. In one database transaction: write the row, record the save id, delete the
   journal entry. This is the only commit point; `Saved` is reported only
   after it.

A failure before step 5 leaves the task unchanged: the file is restored from
the journal at once, or by the next rollback (at daemon start before the
scheduler runs, and before every definition read or write) if the process
stopped in between. Preview, navigation and cancellation write nothing.

Each save carries a save id. A repeated save with the same id returns the
saved task without writing again. When a save's answer is lost the caller
reports the outcome as uncertain, never as saved, and reconciles by save id:
applied, not applied (the draft is kept and reviewed against the current
baseline), or still pending. A create whose answer was lost is therefore never
duplicated.

A save changes only the definition. It never touches a run in progress, its
terminals or its admitted settings; the scheduler reads the new definition at
its next admission.

## Shared runtime, storage and streaming contracts (WI 0078)

These contracts close the open engineering decisions of the nextgen audit
(`aspec/review-notes/nextgen-audit-2026-11-20.md`, IDs in parentheses). Mount
authority (A01) and the host-ping resolver (A02) are in
[`security.md`](./security.md).

### Process-scoped and session-scoped settings (A03)

A process binds some settings once, when `Engines` is constructed. They are
described by one Layer 0 value, `ProcessBinding`:

| Field | Config key / source | Bound by |
|---|---|---|
| `runtime_kind: RuntimeKind` | `runtime.kind` | the constructed runtime engine |
| `builtin_state_dir: Option<PathBuf>` (builtin only) | `AWMAN_RUNTIME_BUILTIN_STATE_DIR`, `runtime.builtin.stateDir` | the process-wide builtin runtime |
| `auth_refresh: AuthRefreshSettings` | `agents.auth.refresh.{enabled,threshold,tick}` | the credential-refresh monitor |

Everything else is session-scoped and is resolved from each session's
`EffectiveConfig` at launch (builtin network, vCPUs, memory, disks, image
sources, agent selection and flags, workflow and automation settings).

`runtime.kind` is global-only and accepts `docker` (default), `apple`
and `builtin`. The retired values `sbx` and `docker-sbx-experimental` are refused
from every source with a removal message and exit 2 (see
[docs/11-runtimes.md](../../docs/11-runtimes.md)); `builtin` is experimental. The builtin microVM is an
experimental preview on macOS Apple Silicon and Linux x86_64 GNU with KVM;
Linux ARM64 remains gated. Unsupported platforms fail explicitly. Builtin
session settings use the `runtime.builtin` object; `stateDir` is process-scoped
and the other settings are session-scoped as listed above. The optional
`runtime.builtin.builder.enabled` builds only through a local Docker Engine
selected by a Unix-socket `docker-local` source or an Apple Containers store
selected by `apple-local`, and imports from that same source. Registry, archive,
remote Docker and unconfigured sources cannot select a builder. `Ready` and
`SessionSetup` may build according to their individual policies;
`ImportOnly` (workflow preflight, dynamic workflows and squad evaluation) and
`CheckOnly` never build or probe a builder. `awman init` uses the selected
runtime's image build operation and does not use the builtin image builder.

- The effective process config is resolved exactly once, from global file,
  environment and startup `--set` in the normal precedence, **before** any
  runtime, credential monitor or `Core` is constructed. A one-shot CLI invocation
  binds the same global/env/startup settings as the multi-session daemon and
  TUI. Process-scoped keys are global-only: a repository or project layer that
  sets one is a configuration error naming the key, so a command never
  launches from one surface and is refused from another. `Engines` keeps the
  `ProcessBinding` it was built from, and construction fails if the engine it
  built does not report the bound `runtime_kind`. Daemon bootstrap uses that
  same resolved config; it never resolves a second, different one.
- A command-local `--set` (TUI command box, API `args`) is applied to the
  command's session clone and that session's `ProcessBinding` is compared with
  the process's before any command, queue row, session or runtime resource is
  allocated. Equal effective values are accepted. A difference is refused with
  `CommandError::ProcessScopedSetting { key, bound, requested }`, API error code
  `process_scoped_setting` (HTTP 409), and the message
  ``` `<key>` is fixed for this awman process (running with <bound>; requested <requested>). Restart the daemon or TUI with `--set <key>=<requested>`, or change the global config and restart. ```
  Engines are never rebuilt or hot-swapped under live sessions.
- A value the bound engine would ignore is never accepted silently, and no
  other isolation backend is substituted. `runtime.builtin.stateDir` is a
  process-scoped key and is therefore global-only like the others.

### Store opening and legacy migration (A04, A10)

`DataPaths::open_session_store(legacy_root)` is the only way a foreground or
daemon producer obtains the on-disk `SqliteSessionStore`. Embedded callers that
already hold a store (including in-memory) pass it in; nobody opens the
database by path a second time, and a failed open is an error, never a reason
to open or create another database. `AgentLaunchFrontend::automation_host`
returns a typed `AutomationHosting` (`Foreground` | `Shared(AutomationHost)`),
fallibly; a storage failure is not `Foreground`.

- **Lock.** The whole decide/copy/publish/retire sequence and the following
  open run under an OS-held exclusive lock on `<data root>/awman.db.migrate.lock`
  (`private_files::lock_private_exclusive`), waited for at most 30 s. The lock
  dies with its process; there is no age-based stealing.
- **Journal.** `<data root>/awman.db.migration.json` (private, written by
  staged atomic rename and fsynced before any copy):
  `{ "schema": 1, "migration_id": <uuid>, "source": <abs path>, "files": [{ "name": "awman.db" | "awman.db-wal" | "awman.db-shm", "len": u64, "sha256": hex }], "phase": "staging" | "verified" | "publishing" | "published", "started_at": rfc3339 }`.
- **Staging.** Files are copied into the private directory
  `<data root>/.awman.db.migrating-<migration_id>/`, fsynced and compared with
  the journal hashes (`verified`); they are then renamed into place, sidecars
  first and `awman.db` last (`publishing` → `published`); the legacy files are
  renamed aside as a backup and the journal and staging directory are removed
  last. Originals and backups are kept until then.
- **Resume.** In every phase, including `published`, the journal must name
  the current legacy source and every existing destination file must be
  recorded in the journal and equal its hash. A mismatch preserves both stores
  and the journal and returns `StoreMigrationConflict`; legacy retirement is
  forbidden until verification succeeds. A published journal with no destination
  is discarded; a pre-publication journal with no destination restarts from the
  untouched legacy files. A journal with no matching source and no destination
  is stale and is removed with its staging directory. Existing backup collisions
  preserve a non-identical legacy file as `<name>.pre-migration.<migration_id>`;
  only a byte-identical legacy copy may be removed. An explicit-root layout
  whose legacy and destination roots are equal is never migrated onto itself.
- **Conflict.** A legacy database and a destination database that the journal
  does not explain are two independent stores. Nothing is copied, merged,
  renamed or deleted (WAL/SHM included); the open fails with
  `DataError::StoreMigrationConflict { legacy, current }`, whose message names
  both paths, says both were preserved, and tells the user to stop awman, back
  both up, and move (not delete) the one they do not want to keep out of the
  way before retrying. Foreground commands fail the same way; they do not run
  on either database.

### Durable completion before publication (A05)

`AutomationHost` publishes through a typed `LifecyclePublisher`, not a
fire-and-forget closure: `reserve(payloads) -> LifecycleProjection` assigns the
next `<attempt>:<sequence>` cursors without writing, `publish(&projection)`
appends to `events.log`, waits for the flush acknowledgement and only then fans
out to live subscribers, and `emit(payload)` remains for non-terminal progress.

A turn completion (headless and guarded alike) is, in order:

1. Bound the result. A serialized result above the existing 8 MiB store limit
   becomes a `failed` turn with code `result_too_large`, no final message and
   `completion_verified = false`; it is never stored truncated as success.
2. `reserve` the terminal events (at most 8, at most 16 MiB: the store's
   existing projection bound).
3. For a headless final turn, one SQLite transaction commits the turn result,
   the execution transition to `ended`, the command's automation projection and
   `pending_events_json` = that projection. An interactive turn commits its turn,
   active execution snapshot and pending batch together; later turns remain
   possible. Its ended snapshot, assurance and command result commit separately
   before the final lifecycle publication.
4. `publish` the projection; on acknowledgement `clear_pending_events(cursor)`.
5. Finalize the command row and return the result. The existing
   `pending_events_json IS NULL` guards keep a command from finalizing earlier.

Profile export/writer cleanup has a separate durable
`agent_profile_cleanup` pending/complete/failed journal registered before launch.
Native turn facts stay immutable. Only this owned post-execution outcome can
downgrade command/execution cleanup, preserving an existing primary failure.
Command finalizers refuse pending cleanup; foreground completion waits for
`ProfileSession::leave`. Restart treats unresolved ownership as unconfirmed,
never upgrades it to success. The synchronous controller uses the same ordered
flush/sync acknowledgement protocol without waiting on an async writer task.

Failure handling:

- Any failed write before step 3 commits (delivery mark, observation, revision
  CAS, the transaction itself) stops the run: the agent is cancelled, owned
  resources are released, no completion event is published, and the caller gets
  a storage error and a non-zero exit with `completion_verified = false`.
- A failure in step 4 leaves the committed row with its pending projection. The
  running process returns a storage error ("recorded, not yet published") and
  writes no contradictory failure record. `ApiCommandLog::recover_lifecycle`
  publishes the batch exactly once on the next open (cursor and content match
  replays harmlessly; a conflict fails), then the command is finalized from the
  committed state. Replay and reconnect therefore always agree with the
  database. Recoverable failures also run this reconciliation in-process.
  Permanent storage failure remains recovery-required and is exposed by an
  id-less `operation_error` SSE frame with `storage_error`, followed by stream
  closure. A full disk adds `"reason":"storage_full"` and says "no space left on
  device" in the message. It allocates no replay cursor, asserts no durable command completion,
  and tells the caller to repair storage/restart without resubmitting the task.
- Task input is delivered at most once. No failure or recovery path re-queues
  a command or re-sends a turn; an unacknowledged turn becomes
  `delivery_unknown` and an acknowledged one `execution_lost`, as before.

### Phase transcripts and startup grace (A08)

`ResolvedContainerOptions::{startup_grace, full_transcript}` are part of the
backend-neutral launch contract and every container-tier backend, builtin
included, honours them. `StartupGrace(Duration::MAX)` disables the first-byte
timeout only; cancellation and overall deadlines still apply.

A full transcript is spooled to disk, not held in memory:

- **Location and privacy.** An unnamed, delete-on-close file created with
  `tempfile::tempfile_in` inside `<data home>/spool/transcripts/`, a directory
  created and checked with `private_files::create_private_dir` (owner-only). The
  bytes written are the already-redacted stream.
- **Memory bound.** At most the default 100-line tail plus a 64 KiB write
  buffer per transcript stays in RAM. Consumers read the spool through a
  reader; no interface returns a spooled transcript above 1 MiB as one
  in-memory string.
- **Cleanup.** The file has no name, so it disappears when the owning
  execution drops it or the process dies; there is nothing to sweep.
- **Storage failure.** A write error, or reaching the 256 MiB per-step cap,
  stops spooling and is reported: the transcript handed to failure reports and
  remediation agents starts with
  `[awman: transcript incomplete after <n> bytes: <error>; the last 100 lines follow]`,
  and a warning is shown to the user. The step keeps its real exit status. A
  directory that cannot be made private fails the step before it starts. There
  is no silent tail-only fallback.

### Remote event streams (A13–A15)

One bounded decoder, `SseDecoder` (Layer 1, `engine::remote`), frames bytes
before any text decoding:

- Frames end at a blank line; `LF` and `CRLF` line endings, `data:` with or
  without one leading space, multi-line `data`, `id:`, `event:` and comment
  lines are supported. UTF-8 is decoded per complete frame, never per HTTP chunk.
- `MAX_SSE_FRAME_BYTES = 16 MiB` (twice the largest storable turn result). The
  buffer never holds more than one frame plus one read chunk. An oversized
  frame ends the follow with `EngineError::RemoteProtocol`; it is not retried,
  because replay would resend the same frame.
- A complete frame that is not valid UTF-8 or not a decodable event is a typed
  `Malformed` outcome: it is counted, reported to the user once at the end
  ("N events could not be decoded"), its `id:` still advances the cursor, and
  the stream continues.

A stream ends in exactly one of `Done` (the terminal event was delivered),
`Detached` (local cancellation; the server job is not cancelled and no request
is sent) or `Incomplete` (EOF or transport error before `Done`, including EOF
inside a frame). A transport ending is never treated as the command ending.

- Cancellation is a `CancellationToken` selected against connection
  establishment, every stream read and every reconnect delay.
- `Incomplete` reconnects with `Last-Event-ID: <attempt>:<sequence>` of the
  last event the sink accepted. The command is never resubmitted. Retries are
  bounded to 5 consecutive attempts that deliver no new event, with delays of
  2, 4, 8, 16 and 30 seconds; progress resets the count. Exhaustion reports an
  incomplete follow (non-zero exit) with the status command to use.
- The server's replay rule is unchanged (`ReplayFrom`): a kept attempt replays
  strictly after the cursor; an unknown, purged or future attempt replays the
  current attempt from its start. The client suppresses any event whose cursor
  is not greater than the last delivered one. Frames without an `id:` are
  live-only: delivered, never used as a cursor.

### ACP queue bounds (A25)

Every ACP queue is bounded by items and by bytes (the byte cost of an item is
the length of the wire line it came from). No queue is unbounded.

| Queue | Items | Bytes | When full |
|---|---|---|---|
| transport stdout (container → client) | 1024 | 8 MiB | reader stops reading (backpressure) |
| transport stdin (client → container) | 64 | 8 MiB | sender waits; cancellable |
| transport stderr (diagnostics) | 1024 | 1 MiB | oldest dropped, with a counted "N bytes of agent stderr dropped" notice |
| session diagnostics (stderr and protocol warnings awaiting the frontend) | 256 | — | newest dropped and counted; one "N agent diagnostics dropped" warning when the session's diagnostics are taken |
| bulk updates (session updates, output chunks) | 1024 | 8 MiB | coalesce, then backpressure |
| control (permission requests, responses to client requests, agent-initiated requests) | 64 | 8 MiB | `EngineError::AcpOverflow { queue }`: session cancelled, explicit failure |
| pending client → agent requests | 64 | — | new request fails with `AcpOverflow` |

8 MiB equals `MAX_ACP_LINE_BYTES`, so one maximum-size valid line always fits;
worst-case queued memory per session is under 48 MiB including the framer.
The framer and bounded decode-ahead share 8 MiB (plus one read chunk), so
control and RPC responses can be decoded while bulk remains saturated within
that window. Unread RPC responses retain control credit until consumed/dropped.
A merged update must fit its byte budget; an oversized update fails with
`AcpOverflow { queue: "bulk" }`. Other surfaced queue names are
`transport_stdout`, `control`, and `pending_requests`; `stdin` is used only
for a non-waiting teardown send. Outbound lines beyond the line cap are refused
before charging a queue. A bridge unable to wait (currently builtin stdout)
charges before enqueue and fails with `transport_stdout` overflow. Docker/Apple
readers backpressure. Stderr ingress drops/counts new chunks while its pump is
stalled; the bounded diagnostic ring drops oldest. Both are counted and bounded.
Stdin credit returns after a reporting bridge writes to the child; builtin
currently releases on client hand-off. Teardown sends session/permission
cancellations only when stdin space is immediately available, then cancels the
transport and execution without waiting for a wedged peer.

- Control and bulk are separate queues. The driver polls control first, and it
  never waits for a control message without draining bulk at the same time, so
  a saturated bulk queue cannot block a permission reply, a prompt result or
  protocol progress.
- Only replaceable state is coalesced (latest value wins for the same key:
  plan, tool-call status, usage, mode/command lists). Message and output
  chunks, permission requests and results are never dropped; when they cannot
  be queued the reader stops reading and the container blocks on its pipe.
- Cancellation never depends on queue space: every blocked send and receive
  selects on the session's cancellation token, and cancelling stops the reader
  task and releases what is queued.

### Host settings delivery

`AgentDefinition.host_settings` describes positive HOME-relative configuration
selection for each first-party adapter. `engine::agent::host_settings` applies it
before the shared secure session seed reader opens entries; both overlays and
private session-storage seeds use it. A custom definition selects its declared
settings root in full unless it sets `settings.host_paths`, an approved list of
files and subtrees relative to `settings.host_dir`. The list becomes the
definition's `HostSettingsSpec.paths` (each entry joined to `host_dir`), so it
goes through the same selection function as a first-party adapter: an entry
selects that file or that whole subtree, the directories leading to it are
entered, and every other entry of the settings root is skipped before it is
inspected, opened or counted. An empty list selects nothing and gives the
agent empty private storage. An ancestor entered only to reach a listed path
must be a directory; a regular file there is refused before reading its bytes.
Custom-agent admission validates the selected tree with the secure copy reader
in read-only mode before image preparation. Launch staging repeats validation
to reject input changes. Explicit settings profiles retain their separate
selection contract. Staging, the session-storage seed and queued
admission's "would this launch deliver host settings" question all call this
one function, so they cannot disagree. The launch's copy policy (below) and
every file check apply to what is selected, and an unsafe selected entry still
refuses the launch. All container-class runtimes receive private copies, with
no write-back or live-directory fallback. Project skill replacement excludes
native host skill paths at selection time; a host skill that a delivered skill
replaces is named in a skill warning (below). That exclusion applies only to a
skills directory strictly inside the settings root. When `settings.skills_dir`
is the settings root itself or contains it, the root is settings, not a skill
directory: nothing is excluded as a native skill and the selected settings are
copied (`settings.host_paths` is how such a definition narrows what it brings). Profile run trees remain governed by
the profile settings/history contract and are not re-snapshotted as host settings.
Antigravity additionally selects the single regular-file leaf
`.gemini/antigravity-cli/cache/onboarding.json` (`HostSettingsSpec.regular_files`):
its ancestors are entered only to reach it, nothing below or beside it in `cache/`
is selected, and a directory at the leaf is refused before it is opened. The leaf is
copied intact on the ordinary route. `AgentEngine::build_container_options` then runs
`antigravity_setup::preflight` against the effective private `.gemini` tree (or the
entered profile's run tree) and raises `EngineError::AntigravitySetupRequired` when a
task-supplying interactive launch on the default consumer sign-in route has known
incomplete setup; unrecognized state is not treated as complete and no marker is
written or inferred.
Mount guards transfer staged settings ownership to the launch.

#### Copy policy: budgets and exclusions

Every host-settings copy runs under one resolved, immutable policy
(`data::config::host_settings::HostCopyPolicy`): a byte budget, an entry
budget and a list of excluded paths, each with the source that supplied it.
There is no other limit constant for this copy, and no agent, frontend or
runtime has a policy of its own.

| Key | Type | Default | Meaning |
|---|---|---|---|
| `agents.hostSettings.maxBytes` | size | `128MiB` (134,217,728 bytes) | Most file bytes one settings root may copy. |
| `agents.hostSettings.maxEntries` | int | `5000` | Most entries (files plus directories) one settings root may copy. |
| `agents.hostSettings.overrides.<agent>.maxBytes` | size | unset | Byte budget for that agent. |
| `agents.hostSettings.overrides.<agent>.maxEntries` | int | unset | Entry budget for that agent. |
| `agents.hostSettings.overrides.<agent>.exclude` | list | `[]` | HOME-relative paths of that agent's settings that are not copied. |

- **One schema for every agent.** `<agent>` is the name the launch uses: a
  built-in agent or a custom definition's name. Nothing dispatches on a
  provider name, a directory name or a file size, and no exclusion is built
  in. This map uses the custom agent stem grammar (1–64 characters), including
  its full length; other catalogue map-name limits are unchanged. An entry
  for a name that matches no installed agent is valid and unused.
- **Scope and precedence.** The keys are accepted in the global, project and
  repo files and as `--set`/environment overrides, and resolve through the
  catalogue like every other key ("Configuration precedence"). They are not
  accepted in a squad task file. `overrides` is a per-entry map: a higher
  layer that sets one agent's `maxBytes` leaves that agent's other settings
  and every other agent's entry as the lower layers set them.
- **Budgets.** An agent's value is used where it is set, otherwise the common
  value, otherwise the default. Each is finite: `maxBytes` is between 1 KiB
  and 64 GiB and `maxEntries` between 1 and 1,000,000; there is no unlimited
  value. A configured value is used exactly as written, including one below
  the default. A copy of exactly the budget succeeds and one byte or one
  entry more does not.
- **Exclusion lists replace.** `exclude` is one value: the highest layer that
  sets it supplies the whole list, `[]` clears the lists below it, and a layer
  that does not set it inherits. Lists are never concatenated.
- **Exclusion paths are literal.** Each entry is a normalized HOME-relative
  path of a file or a directory (a directory excludes everything below it),
  for example `.codex/plugins/cache`. Matching is by path component, never by
  string prefix. An entry is refused when it is empty, absolute or
  drive-qualified, contains `.`, `..`, an empty component, a backslash, a
  control character, a comma or leading or trailing whitespace, is longer than
  1024 bytes, repeats another entry or lies inside one; a list holds at most
  64 entries. There are no patterns, no negation and no link resolution.
  These are checked wherever the value is read (a file, `--set`, the
  environment, a save).
- **Exclusions belong to the launched agent's roots.** When a launch resolves
  its policy, every entry must be at or below one of the settings roots that
  agent's definition declares (its settings directories and session-storage
  seeds); otherwise the launch is refused, naming the entry, the key and the
  layer that set it. A valid path that does not exist is not an error and
  excludes whatever appears there later.
- **Exclusion is selection.** The effective selection is the definition's
  approved positive selection, minus its mandatory exclusions, minus the
  policy's exclusions. An excluded entry is never opened, inspected, counted
  or traversed, an ancestor needed only to reach excluded content is not
  entered, and a root whose every selected entry is excluded is not opened at
  all. Exclusions can only narrow: they cannot add a path a custom
  `settings.host_paths` list did not approve, cannot undo a mandatory
  credential or deny-list exclusion, and do not affect generated credentials,
  generated trust files or delivered project skills. Every entry that remains
  selected is copied in full, with every file check, or the launch is refused.
  awman never deletes host data and an exclusion never becomes a mount.
- **Resolved once, used everywhere.** Layer 2 resolves the policy once per
  launch from the session's effective configuration, the launched agent's
  name and its roots, and hands the same value to custom-agent preflight,
  overlay staging, session-storage seeds and the delivery query that queued
  admission uses. The delivery query answers for the remaining selection: it
  reports no host settings when exclusions remove them all, and still reports
  delivery for generated material.
- **Accounting scope.** Budgets apply to each settings root separately, as
  one seed operation; they are not multiplied by selected paths and are not a
  process-wide or per-launch total. A launch may therefore copy up to the
  budget for each root it stages, and concurrent launches each make their own
  copy. Recovery reports the sum of observations across roots as a lower bound
  when any root is unmeasured or partial, and the aggregate file-byte upper
  bound of the proposed per-root budget for disk planning. Generated files
  and temporary overhead are additional; this is not a process-wide limit.
  Profile import and export keep their own separate limits and are not
  governed by these keys.

#### Budget failure, inventory and streaming

- **Typed failure.** Exceeding a budget is
  `EngineError::HostSettingsBudget`, carrying
  `data::host_settings_report::HostSettingsBudgetExceeded`: the agent, the
  root, the exceeded dimension (bytes or entries), the limit and its source,
  the bytes and entries observed before the copy stopped, whether those
  observations are complete, and the entry at which the budget was crossed.
  Its stable code is `host_settings_budget_exceeded`. Nothing above Layer 1
  reads the message to learn any of this. The crossing entry is where
  counting stopped, not necessarily what is large. Link, ownership,
  special-file, deny-list and platform refusals keep their own errors and are
  never reported as a budget failure.
- **Inventory.** `OverlayEngine::host_settings_inventory` answers what the
  selection holds at one directory level: one row per child with its logical
  file bytes and entry count, plus the largest files observed. It uses the
  same selection (exclusions included) and the same descriptor-relative
  no-follow traversal as the copy, reads metadata only and never file
  contents, counts each file once, and is bounded in entries, depth, rows and
  time and can be cancelled. A bounded or cancelled inventory is marked
  incomplete: its figures are lower bounds and it claims neither a total nor a
  largest entry. A complete inventory is still an estimate of a later copy.
  An inventory that cannot be produced never prevents an explicit budget.
- **Streaming.** A file that is copied unchanged is streamed through
  `safe_tree::copy_stable_at` with a fixed working buffer, so memory does not
  grow with the file. It makes the same checks as the buffered reader
  (regular file, identity, ownership, single link, size and times before and
  after) with the same bounded retries for host-owned files. It writes only
  into the private staging directory, removes the destination of a failed or
  unstable attempt before retrying, and verifies the bytes written. Files
  that must be parsed or transformed keep their own explicit buffer limits,
  which a copy budget does not raise.
- **Failure leaves nothing.** A budget failure, a refused entry, a write
  failure (including a full disk), an overflow or a cancellation fails the
  whole seed. The staging directory is owned by a guard and is removed; a
  partial settings tree is never mounted.

#### Recovery

Recovery from a budget failure is one Layer 2 flow
(`command::launch::host_settings_recovery`) used by every launcher, at the
build step and at custom-agent preflight. A prompted launch's preflight
decision is recorded for the invocation, so its build uses it without asking
again. Workflow admission is not interactive: there, an interactive run
defers a custom agent's budget failure to the step's build (the same flow,
asked through the workflow's shared frontend; parallel steps ask one at a
time), and a non-interactive run refuses at admission with the unattended
failure. Queued project jobs need no separate policy fingerprint: their
revalidation already refuses any change between the owner's current and the
frozen effective configuration, which includes every `agents.hostSettings`
key, and their launches run on the frozen configuration.

- Layer 2 owns the offered choices, their words and availability, validation
  of every answer, suggested limits, the exclusion proposal, the persistence
  scope, the write and the retry. It asks through one `LaunchReports` method,
  `ask_host_settings_recovery`, whose default answers `Unavailable`; only a
  frontend with a person at it overrides it. A frontend renders the stage it
  is handed and returns a typed answer.
- The choices are: inspect sizes, change the byte and entry limits, propose
  exclusions (from an inventory row or a typed path), retry with the pending
  changes for this launch, save them and retry, retry unchanged after the
  source was changed externally, and cancel. Dismissal cancels. Limits and
  exclusions may be combined. Nothing is preselected, and no limit is raised
  or path excluded without an explicit answer.
- **This launch only.** Pending changes are applied as a launch-scoped
  adjustment over the resolved policy. The adjustment is held by the command
  invocation (`HostSettingsDecisions`), keyed by agent, and is used by that
  invocation's later launches of the same agent; it is never written and
  never reaches another invocation.
- **Saved.** Saving writes only the per-agent keys
  (`agents.hostSettings.overrides.<agent>.*`) to one explicit file: global,
  the current repo, or the session's named project, where the scope exists
  and the caller is authorised. Storage checks the file at save time and
  may create a missing config file. The exclusion list written is the reviewed complete
  list, starting from the effective one. The write is planned and previewed
  in Layer 0, re-reads the file and refuses if it changed, replaces it
  atomically and touches no other key. A scope at which a higher layer
  already sets the key is shown as masked with the winning layer, and does not
  change which file wins. The explicit retry uses the approved invocation
  adjustment even when the saved value is masked on subsequent invocations. A failed write is reported as failed and
  the user may still retry for this launch only.
- **Retry.** A retry repeats option resolution and the build with the same
  run options, task and frontend. It does not repeat admission, worktree,
  image or credential preparation and cannot deliver a task twice. The source
  is validated again on every attempt; a second budget failure is reported
  again with its new figures and nothing escalates automatically.
- **Unattended.** When no decision can be asked for (headless, JSON, API,
  worker, squad, queued), the launch fails at once with
  `CommandError::HostSettingsBudget`: the report, the remediation inputs and
  exit class 2. A cancelled recovery is `Aborted` (130). `--yes`, yolo and
  agent auto-approval are not answers to this question. Recovery authority uses
  the resolved command mode, so a headless/JSON TUI is unattended too. The
  instance command adapter uses that same mode for prerequisite reports and
  unattended answer profiles; it cannot block on an earlier modal review.
  An invocation cancelled before or during diagnostics ends with 130, not a
  budget refusal. A remote or queued
  caller cannot supply `agents.hostSettings.*` overrides or save owner
  configuration; its launches use the owner's frozen effective configuration.

Host trees are read by trust class, never by spelling:

- **Host-owned roots** are `$HOME` and the host-owned parts of the data home
  (global skills and libraries, profile generations) and the temporary
  directory: trees no container can write. Each one is resolved once, where
  it is produced (`EnvSnapshot::home_dir`, `data_home`, `temp_dir`), as a
  typed trusted base (`path_guard::TrustedBase`), so system aliases such as
  macOS `/var` or `/tmp`, a symlinked `/home`, or a relocated data home
  resolve before any no-follow check. Paths below a base extend it lexically
  and are never canonicalized again: every component is opened with no-follow
  (a link below the base is refused, not followed) and every file with
  `O_NOFOLLOW|O_NONBLOCK`, followed by an `fstat` regular-file check.
  Existence checks use the same spelling as the reader. No pinning copy is
  made, and nothing is ever staged beside or inside the root.
- **Guest-writable roots** are repositories, context, outputs and profile run
  trees. Their admitted roots are already canonical (mount authority). They
  keep descriptor pinning against name exchange. On hosts without `O_PATH`,
  the pin is staged in an awman-owned directory on the same filesystem: the
  profile's `runs` directory for run trees, and `<data home>/tmp` (created
  `0700`) for a repository's selected skills. `linkat` cannot cross
  filesystems, so on such hosts (macOS) a repository on a different volume
  from the data home cannot deliver its skills: the launch is refused,
  naming the file and the fixes (move the repository to the data home's
  volume, or install the skill in the global skill library). A host-owned
  root never uses pinning.
- **Host seeds follow the security contract.** Selected links, special files,
  hard links and files owned by another user refuse the launch at once (see
  `security.md`); a selection over its copy budget fails with the typed budget
  report above. The refusal names the exact entry, the
  reason, and how to fix it. Only a change of identity (device and inode) or
  of size, times or link count while a file is read is retried: a host-owned
  file (for example `~/.claude.json`, which host agents rewrite constantly) is
  reread a bounded number of times before it counts as a refusal; a
  guest-writable file is refused on its first change. Reading never creates
  links or entries in any host-owned directory, so concurrent launches cannot
  disturb each other's identity checks.

### Skill sources and warnings

The rules are in `security.md` ("Prelaunch worktree cleanup and project
skills"); this is where they live in the code.

- **No masks.** There is no container option, mount or backend check that
  hides a repository skill folder. In a named project only the plan's own
  repository roots may be mounted beneath `/workspace/repos`; directory
  overlays do not create an exception to that restriction.
- **Selection** is a pure Layer 0 decision in `data::fs::skill_dirs`: given
  the setup root, the effective `skills.setupDir` and the launched agent's
  `repo_skill_discovery`, it returns the one selected folder and the other
  candidates it saw. Launch, discovery listing, authoring and queued
  admission all call it, so they cannot disagree.
- **Resolution** (`SkillDirs::resolve`) returns the delivered files and the
  collisions it settled, each with its winner. It never returns an error for
  a collision. A selected or planned path is not an active source without verified
  `<name>/SKILL.md` content; use resolved names, origins and files for delivery.
  Do not skip safety checks on selected content or switch from an empty existing
  primary candidate to a populated fallback. Explicit overlays resolve independently.
- **Inventory** of repository discovery is a read in the same module, over
  the mounted roots and the directories down to the working directory. It
  returns folders and skill names, never file contents, and never fails a
  launch.
- **Collision reporting.** A collision requires distinct sources with the same
  effective directory-based skill name; repeated references to one source are
  deduplicated. Engines retain structured records beside options. A central renderer
  aggregates every observed collision for each named-project agent launch into exactly
  one `skill collision:` `Warning` UserMessage through the shared launch sink before
  agent start; no frontend composes it. Include all observed names, sources, repository
  labels, winners or agent-controlled precedence, and applicable remedies. Separate
  diagnostics for missing paths, unsafe paths, incomplete inventory and missing
  capabilities do not use the collision prefix. Bounded incomplete inventory is advisory.
  A collision never blocks, delays, asks approval, changes admission or changes success
  or exit status on any route, including Default, named projects, workflows, squads and
  queued jobs. Independent safety and capability errors retain their existing behavior.
- `skill_delivery_unsupported` remains only for capability refusals: skills
  named explicitly for an agent with no native skills directory, and an
  invalid native skills path.
- **Mounts follow what is delivered.** A named project stages its carrier
  only when the resolved set has files. No skills means no carrier and no
  skill mount, whether or not a setup skill folder exists, so an empty
  delivery can never collide with the settings mount.
- **Settings and skills destinations.** The settings directory stays one
  writable private mount and delivered skills stay read-only. A skills
  destination strictly inside the settings directory nests through the typed
  mount pair; a disjoint one is an ordinary mount. A named project's carrier
  whose destination is the settings directory itself, or contains it, cannot
  be delivered without hiding the writable settings: with skills to deliver
  that launch is refused with `skill_destination_conflict`, naming both paths
  and suggesting a separate or nested destination.
- **Early validation.** `OverlayEngine::check_skill_delivery` is the pure
  form of both refusals (no staging, no mounts). Stage 1 admission of chat
  and prompt launches and workflow admission call it with the launch's
  actual skill request, after the definition is resolved and before a
  worktree, image, credential or container exists. The option builder's
  mount validation stays as the final check.
  Default-session bulk requests use that route's hand-authored global skill
  discovery before preparation too: a nonempty request needs a destination,
  while an empty request remains allowed.
- **Carrier ownership.** A carrier that was staged but whose launch is then
  refused is released before the error is returned: the overlay build drops
  the carriers it staged when it fails, and the option builder takes
  ownership of them as soon as overlays resolve. After any refusal the
  overlay engine holds no pending carrier.

Provider layouts were reviewed against the [Codex configuration reference](https://learn.chatgpt.com/docs/config-file/config-reference),
[OpenCode configuration](https://opencode.ai/docs/config/),
[Copilot configuration directory](https://docs.github.com/en/copilot/reference/copilot-cli-reference/cli-config-dir-reference),
[Cline configuration](https://github.com/cline/cline/blob/main/docs/getting-started/config.mdx),
and [Antigravity CLI settings](https://antigravity.google/docs/cli/using).
Cursor intentionally retains its existing no-host-seed policy. Claude retains
its settings transformations and separate access-token delivery while using
the same bounded reader and explicit input selection as the other adapters.
