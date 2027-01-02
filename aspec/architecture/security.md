# Security

## Custom agent definitions

Repository definitions require approval for their current content hash. Global
definitions also require approval when they declare `[ping]`. Approval covers the
TOML and any referenced Dockerfile bytes; worktree sessions use the invoker's
definition root and trust key. Only the registry constructs a `ResolvedAgent`,
which rendering, provisioning, image preparation and host ping execution require.
Review-only `UntrustedAgent` data cannot be passed to these sinks. Engines never
prompt or grant approval implicitly.

Custom agent definitions never cause host execution except through their optional
`[ping]`, run by `HostAgentPinger` only during a full `awman ready` (never
`--prepare-only`) and only after approval for the exact definition hash and
canonical resolved executable path. Approval also binds a missing-program
sentinel; changes to PATH resolution or a symlink target require approval
again. `ResolvedAgent` pins the approved canonical program for execution, so
the path cannot change between review and spawn. Existing approvals that bind
only the definition hash must be renewed before a custom ping. The approval
prompt shows the exact host command and resolved path; without `[ping]`,
`ready` skips the host check. Non-ping approvals are unchanged.

Custom host pings are argv-only, append one fixed greeting, run in a fresh private
scratch directory and time out after 10 seconds during `ready`, with the child
killed on drop. Ready launches host checks concurrently and reports their
results together after the batch finishes; a timeout is a summary warning.
Credential-refresh pings retain their separate 60-second timeout.
Definition environment fields apply only inside containers. Automatic credential
refresh remains first-party only. Container install steps use JSON exec-form RUN
instructions so shell continuations and heredocs cannot consume later Dockerfile
instructions. Definition strings reject terminal control characters.

Settings mounts reject protected host paths, their descendants and their ancestors,
using ASCII case-insensitive comparisons on every OS. The mount boundary also
canonicalizes the source relative to canonical HOME and refuses symlink targets
outside HOME or overlapping protected paths. Protection is by real location, not
spelling: the session's actual awman data home (including an XDG or
`AWMAN_CONFIG_HOME` location, which holds the trust store and global definitions)
and the canonical target of every protected directory (a relocated `~/.awman` or
`~/.ssh` symlink) are refused too, as are their ancestors. Approval records use bounded private
file reads and atomic mode-0600 writes; malformed or unsafe stores grant no trust.

An existing headerless agent Dockerfile is user-owned and may differ from the
approved definition's recipe. A matching generated header proves only the input
hash, not the body. The engine exposes a typed preview and warns every time a
divergent body is used, including a forged header. Remove the header line to take
ownership, or delete the file to regenerate it. These files are image build inputs
and need review independently when their contents differ from the approved recipe.

Session configuration copies obey the same real-location boundary as settings
mounts, including the actual awman data home and relocated protected aliases.
Copy traversal and file reads use held directory descriptors and no-follow opens;
links and unsafe entries fail the launch rather than silently dropping policy.
An absent config starts empty. Platforms without secure traversal refuse an
existing config. Copies are bounded and private, and never written back.

Yolo means the same for every agent, built-in aw, Cursor and OpenCode 2
included: a yolo that a frontend default, `--dynamic` or Squad implies has the
effect of an explicit `--yolo`, and no agent asks for a separate authorization.
An explicit mode that an agent cannot deliver is refused (`agent_mode_unsupported`);
a defaulted one is not applied and a warning says so.
Version observations are diagnostics, not a launch gate:
an unreadable, unknown or newer version only warns, and only a confirmed wrong
OpenCode major refuses. No exact-version pin or tested-build approval exists.
Resolved env grants and secret overrides are registered before runtime output is
published, for agent output and for setup and teardown steps alike. A value, each line
of it and each encoded form are hidden from 8 characters on (spaces around them not
counted), whatever the source: an env grant, a secret override, an agent credential or a
Git or GitHub token. Shorter ones are not hidden, because masking `1`, `{` or `error`
would damage the agent's own records. So a secret of fewer than 8 characters is not
protected, an ordinary setting of 8 or more is masked where it appears, and a number of 8
or more digits can still break a JSON number. A value that is a JSON object is also read
like a login file, as follows. The fixed Git name and email are not secrets and are not
hidden. Also registered are the values of every login file that awman copies or writes into an
agent's private settings: each string of at least 20 characters in the file, by one
rule for all agents, email addresses excepted. A native reattach reads them from the
same files. On a terminal that a person types into, held-back output that is exactly
part of the last 256 bytes typed, while the last of them is at most two seconds old, is
shown at once and remembered, also in logs and API events of that terminal, so
typing is not delayed and a value that a program prints stays hidden beyond what was
typed. Streaming redaction precedes terminal replay, status parsing, logs and
failure tails, and protects secrets spanning byte chunks.

## aw manifests

An aw manifest selects WebAssembly components, native programs, MCP servers and
grants, and its hooks receive the keys a launch delivers. A manifest that the
workspace controls is therefore an executable repository input and needs awman
approval before any launch, on every route. This holds when `-m` or
`AW_MANIFEST` names it explicitly: upstream's exemption for an explicit `-m` is
not an awman authorization. `--yes` and `--yolo` grant no trust. The approval is
awman's own and is decided on the host; awman writes no aw approval record.

**What approval covers.** The exact bytes of the manifest; its **matching sibling
lock** (`aw.toml` → `aw.lock`, `other.toml` → `other.lock`) or the fact that it is
absent; every local component a hook names by `path`; every local plugin as a
directory tree (each file's path, bytes and executable bit; `.git` at the plugin
root excluded); the file a process-granted hook's string
`config.file` names, resolved the way aw resolves it (relative to the hook's
**first** fs grant, or through the grant whose `guest` path holds an absolute
name), or its absence; every repository-level `agents.flags.aw` entry (also one
set by project or task configuration); and the repository- or project-configured
environment that selects the manifest or its mode. Absence is recorded, so
creating a previously missing lock or dependency invalidates approval.
The flags `--fork` and `--add-dir` in repository-level `agents.flags.aw` are part
of an approval but alone do not make a host-owned manifest need one. A
repository-level `env(AW_FORK)` or `env(AW_MANIFEST)` overlay does.

**How inputs are read.** One snapshot per admission, with the bounded,
descriptor-relative, no-follow readers and trust classes used for other
repository inputs. Symbolic links, hard links, special files, entries that change
while being read, inputs over their size or count limits, and sources outside the
launch's authorized mounts are refused (`aw_manifest_uninspectable`) with the
path and the cause. This holds for the user's own aw home too: awman never
follows a link there, and its files must belong to the user and not be writable
by everyone. A path is normalised before it is checked against the mounts. In the
manifest selector (`-m`, `AW_MANIFEST`) `..` may appear anywhere, because aw gets
the resolved path. In a manifest's own hook and plugin paths, which aw resolves
itself, `..` may only lead the path (`../shared/x.wasm`): after a directory name
it is refused, since a link there could make aw read another file than the
reviewed one. For the same reason a process hook's configuration file reached
through an `fs` grant whose host is written with `..` is refused. Upstream following a symlinked explicit manifest does not relax any
of this. A selection that awman cannot inspect (for
example a manifest that exists only in the image) is refused, not assumed
approved.

**Approval, review and the admitted bytes are the same bytes.** The snapshot held
in memory is what is hashed, what the shared review flow shows (permissions and
variable names, the other inputs with executable plugin entries, the manifest line
by line with control characters escaped, digests — never a resolved secret value)
and what the approval records. No path is reopened for an approval purpose; a hash
followed by a fresh path read is not accepted as proof.

**Hand-off to aw.** The guest sees the live, writable workspace, and the manifest
and lock stay ordinary writable files: awman does not deliver a private copy as
the load source and does not mount them read-only. Instead:

- the admitted selection is a sealed value that launch requires; a later flag,
  environment or overlay change cannot select another manifest. A second
  snapshot immediately before runtime creation must have the approved digest
  (`aw_manifest_changed`, naming the file, otherwise). A launch whose flags, aw
  home, image home, mounts, working directory or profile differ from what was
  reviewed, though no file changed, is refused with `aw_manifest_uninspectable`
  naming the difference;
- awman starts aw with one `-m <admitted absolute guest path>`, for a new session
  and for a resume. Started this way, aw loads the manifest without asking and
  without an approval record of its own;
- awman writes no aw trust record, mounts nothing at aw's trust directory and sets
  no `AW_MANIFEST`. That directory is an ordinary private one that lives and ends
  with the launch, so aw can record and clear its own in-session approvals there;
- the files the manifest's hooks reference, which aw itself only compares for a
  manifest with a record, are mounted **read-only** at their guest paths: the
  `mcp.json` with servers of a plugin that may run programs, and the file a
  process-granted hook's `config.file` names. Under `-m`, aw does not ask about a
  change to such a file (verified on aw v0.3.0). A file that was approved as
  absent has nothing to mount; creating it changes the digest at the next launch;
- user-supplied `-m`, `--manifest` and `AW_MANIFEST` are consumed by selection and
  not forwarded, and `AW_HOME`, `XDG_CONFIG_HOME`, `XDG_STATE_HOME` and
  `AW_DEV_COMPONENTS` in a launch environment are refused, as are `HOME`,
  `XDG_DATA_HOME` and `XDG_CACHE_HOME`, so what awman mapped is what aw uses. aw
  runs compiled components from its cache without checking them against a pin, so
  `--cache-dir`, `AW_CACHE_DIR` and any directory overlay at, below or above the
  guest's `.cache/aw` are refused too.

The resulting guarantee: when the container is created, the manifest, its lock
and every input it names are byte-identical to what was approved, and the
referenced process configuration files cannot be rewritten in place during the
run (a replacement made beside one is seen by the next launch's check). From then on aw
applies its own rules for a manifest that changes while it runs. A change that
aw's classifier treats as widening what the agent can do is asked about in a
terminal chat (automation sees a blocked question and never advances) and refused
where nobody can be asked (`AW0230`). A file tool that writes the manifest
directly changes the workspace file but not a headless run already in progress.
Any byte difference invalidates the awman approval for the next launch, workflow
step or retry.

Further rules:

- A workspace-local `path` component that neither the sibling lock nor the hook's
  `sha256` pins is refused (`aw_manifest_unpinned_component`); aw would otherwise
  pin whatever it found on first load. A registry component may be unpinned: it
  is not a repository input.
- A launch whose selected manifest has no complete lock gives a warning on every
  route. Complete means that each `[[hook]]` is pinned in the lock or by its
  `sha256`. It is not a refusal, also with a read-only workspace, where the
  warning adds that aw cannot write the lock; aw's own error then stands. When a
  repository manifest has no lock and the workspace is writable, the review says
  that the first run writes one and that the next launch asks once more.
- No aw runs on the host to compute or check anything, no approval record is
  baked into an image, and the host's own aw trust store is never copied.

**Trust key and store.** The key binds the approved workspace identity (the
canonical root of the invoking checkout of that repository; in a named project the
repository binding's root) and the manifest's repository-relative path. It is a
distinct key kind kept in its own private store file, so an existing custom-agent
approval is never read as a manifest approval, nor the reverse. For each key the
store keeps the eight most recently approved digests, so worktrees that awman
opens from one checkout do not invalidate each other and returning to inputs
approved earlier does not ask again, and the review text of the most recent
approval, which the next review compares with. Review texts are left out when the
store would exceed its size limit (1 MiB); the next review is then shown in full.
The store uses the same private-file rules as other approval records; corrupt,
unknown, unsafe or changed records grant no trust. Its format is version 2. A
version 1 store is read as one approved digest without text per key and is
rewritten at the next approval. A store written by a newer awman is preserved,
never overwritten. No overlay may mount an approval store, by name, through a link
or by a parent directory; this holds for every agent, since one that could write a
store would approve its own setup.

**Where inputs are read and when.** Inputs are read from the **actual execution
worktree**; ordinary awman configuration still comes from the invoking checkout.
Approval is re-checked at every launch, every workflow step and every retry,
including changes between review, image preparation and execution. `exec workflow`
and Squad run one and the same check over the aw agents of their plan before they
build any image; neither has a check of its own.

**Routes.** Every interactive route asks: `chat`, `exec prompt`, `exec workflow`
and `awman ready --agent aw` show the same review. Declining or dismissing cancels
the launch, with no fallback to the host default manifest. Unattended, `--json`,
API, worker and squad routes fail closed (`aw_manifest_untrusted`, exit class 2,
HTTP 403), name the refused manifest and name `awman ready --agent aw` in a
terminal as the remedy. `ready` takes the launch's own selectors (agent flags,
overlays, worktree), so it reviews exactly what was refused. With `--branch` or
`--pr` it creates the worktree when it is missing, as the launch would.
`ready --prepare-only` performs no manifest check.

**Host-owned manifests.** A manifest from the user's aw home is delivered as a
private copy and needs no repository approval for itself, but any
workspace-controlled executable input it references does. There is no blanket
exemption based on where the top-level manifest lives. Every admitted manifest,
host-owned or not, is started through the same route.

**After launch.** awman does not merge manifests, remove gates or widen grants.
aw keeps its own reload and widening-approval behaviour. Edits the agent makes to
a repository manifest or lock are ordinary workspace edits and need fresh awman
approval at the next launch. Approvals given to aw inside a container end with it:
container trust records are never kept or read by awman.

**Secret references.** Names of `{ env = "NAME" }` references, in hook and in
plugin hook configuration, and names in `permissions.env` are compared with the
environment actually delivered to the launch, for the review summary and a
warning only. A value is never read or logged because a manifest names it, and a
manifest never causes a variable to be delivered.

### Kept aw forks

In aw's fork mode (`--fork` or `AW_FORK`, passed through unchanged) the first
accepted manifest edit writes a new manifest and lock in the private copy of the
aw home. That copy ends with the launch, so awman keeps the new pairs in a store
of its own. A kept fork runs only when the user selects it.

- **What is stored.** The store is `<data home>/aw-forks/<worktree key>/`
  (`~/.awman/aw-forks/…` by default). The key is the SHA-256 of the execution
  worktree's resolved host path. The directory holds only `<base>-fork-<n>.toml`
  files and their `.lock`; there is no index.
- **How it is filled.** When a launch ends, on every route, awman copies each new
  fork pair from the private copy. It uses the bounded no-follow readers and takes
  nothing but the `.toml` and its `.lock`: never plugins, components or trust
  records. A fork without a lock is not kept and a message says so. awman assigns
  the name under a store lock (next free number for that base), because aw numbers
  from 1 in every fresh home; two sessions that end at once both keep their forks.
- **Never in the host aw home.** aw runs a fork in `manifests/` by name without
  asking, so a fork written in a container is never placed in the host aw home,
  and container trust records are never kept. Forks that aw made on the host are
  not picked up; they stay usable by name.
- **Selection.** When the worktree has kept forks, its store directory is mounted
  read-only at `/opt/awman/aw-forks`, outside every directory passed with
  `--add-dir`. A kept fork is only ever selected explicitly, with
  `-m /opt/awman/aw-forks/<name>.toml`. Fork mode alone never selects one.
- **Approval.** A kept fork is an input the agent wrote. Once selected it goes
  through the same review as a workspace manifest, whatever it was made from: an
  interactive launch asks once, an unattended one fails `aw_manifest_untrusted`
  naming it. It never falls back to another manifest.
- **Resume.** A session that was started on a kept fork records its guest store
  path, which the resume check allows; the fork is approved as for any launch. A
  session that made a fork resumes the manifest it was started on, as in aw
  itself.
- **Cleanup.** When awman removes a worktree, it removes the worktree's kept
  forks. Forks of a worktree removed with plain Git stay until the user deletes
  their directory. At most 20 forks are kept per worktree; keeping another one
  drops the oldest.

A read-only workspace changes none of this: nothing is written to the workspace.

## aw settings profiles

aw's native session state is broader than what a retained awman profile may hold:
`session.json` selects the manifest a resume runs and is written by the guest,
and `hooks/<hook>/<key>` holds component state, including the default gate's
"always" answers (`always-by-origin`) and the skills hook's approved tool tokens.

- **Retained set.** Per session: `session.json` **re-serialised by awman** from
  validated fields (its `manifest.chosen` written `false`; it is never an
  approval), `conversation.jsonl` and `blobs/`. Nothing else: no manifests,
  plugins, forks, locks, trust records, logs, plugin data or compiled cache, and
  no hook state. The whole `sessions/` tree is never allowlisted. Kept forks have
  their own store, above, with or without a profile.
- **The conversation is always kept; all hook state is dropped, and the drop is
  announced.** No hook is treated differently from another, so the gate's "always"
  answers and the skills hook's tokens never survive. When a run ends, awman names
  the hooks whose state was dropped, never the keys' values. A hook that kept a
  restriction or a record in its state starts without it on resume; the message is
  how the user learns this. Nothing permissive is kept.
- **Each session is judged alone.** An invalid record, conversation header or link
  refuses that session with a reason and never the others. Only a tree that cannot
  be read or bounded as a whole rejects the export, and the run tree is then
  discarded.
- **One sanitizer, three places.** Export of a stopped run; the purge of excluded
  state from a stopped run before a closing profile can persist; and entering a
  run from a retained generation, where anything outside the retained set is
  refused rather than repaired. Current secret redaction and safe-copy limits
  apply. Leases, generations, confirmed runtime cleanup and keeping the previous
  good generation after a failed export are unchanged.
- **Bounded metadata.** Session IDs are discovered from canonical lowercase UUID
  directory names that contain a regular `session.json`, without opening it or
  any transcript or blob. The record is validated separately with a small
  bounded, no-follow read: unknown schema versions, mismatched IDs, a working
  directory outside the guest workspace, relative, non-normalised or
  control-character paths, unsafe links and oversized records are rejected. The
  recorded manifest path is held against the mounts and guest home of the launch
  that resumes the session, not at export. A large conversation or
  blob never fails discovery.
- **Resume.** Only a session owned by the selected profile, named by its full ID
  or by a prefix of at least eight characters that matches exactly one session of
  that profile; never `last` or an ID from another tree. aw always receives the
  full ID. The recorded manifest is mapped through the current launch (workspace
  paths to the execution worktree, aw configuration paths to this launch's fresh
  private host copy, kept-fork paths to this worktree's store), then admitted and
  approved exactly as for a new session and passed with `-m`. A host path from
  `session.json` is never followed. An explicit manifest must be that same
  manifest. A missing recorded manifest is refused with recovery guidance; the
  original manifest or the new-session default is never substituted. A profile
  launch refuses selectors that would move owned state (`--state-dir`,
  `--data-dir`, `AW_STATE_DIR`, `AW_DATA_DIR`, a manifest's `[aw.paths]`); without
  a profile they are accepted.
- **Fresh configuration.** Manifests and plugins stay outside the profile and
  are delivered from the host on every run through the ordinary host-settings
  selection, so budgets, exclusions, ownership checks, cleanup and queued-job
  admission apply to them. No host sessions are imported.

## Guidance:

### Daemon caller identity and network requests

The daemon recognizes two authenticated principals: `Owner`, established by
the owner-only local socket or named pipe, and `ApiKey { id }`, established by
a named API key on a TLS network listener. Request origin is separate from
principal identity and never authenticates a caller. On a network listener,
requests carrying `Origin` or `Sec-Fetch-*` headers are refused with
`origin_not_allowed` before authentication; the local socket ignores `Origin`.
The daemon sends no CORS headers.

- **Trusted work item providers** — `workItems.source` may be repository
  scoped, but `workItems.providers.<name>` definitions are global-only. A
  repository checkout is untrusted input and cannot choose the destination
  that receives a user's provider token or replace trusted provider settings.
  Linear uses the fixed first-party endpoint and receives its API key from the
  receiving awman process's `LINEAR_API_KEY` environment. The repository may
  select `workItems.source = "linear"` and provide a Linear team UUID for
  creation, but cannot configure a provider URL or key. A remote client does
  not forward its Linear key to the server. The key is consumed by awman for
  issue operations and is not granted to the agent unless an independent,
  explicit environment grant authorizes it. Linear issue drafts publish while
  an edit agent runs; cancellation is not rollback. A conflict or uncertain
  create retains the draft for recovery and an uncertain create is not retried.
  HTTP providers must use HTTPS, except for literal loopback HTTP used by a
  local service. Provider URLs must stay under the configured base URL;
  URL validation happens before credentials are attached, redirects are not
  followed, and provider requests have a 5-second connection timeout and a
  15-second total timeout. Responses are limited to 2 MiB and work item
  bodies to 1 MiB. Do not include credentials in provider URLs.

- Never directly execute any code assistant on the developer host machine. Every single code agent action should be executed by running a Docker image that has the agent tool installed and passing an entrypoing command to direct the agentic tool. The one exception below is a confirmed, permanent product decision (WI 0078, audit A02): it is to be preserved and hardened, not removed, and `AGENTS.md` states the same rule.
  - **Sole exception — the `ready` local-agent check** (`HostAgentPinger::ping`
    in `src/engine/ready/host_agent.rs`, originally the
    `ReadyPhase::CheckingLocalAgent` arm): the configured agent's binary IS
    executed on the host only for this one ready-check ping, whose sole effect
    is to cause the host agent to rotate its own credential (and, during
    `awman ready`, to verify it is installed and authenticated).
    **`HostAgentPinger` is the only type in awman permitted to spawn an agent
    binary on the host**; a second such type, or a bare function that does it,
    is a security violation regardless of what it is called. Exactly four
    triggers are authorized, and no others:
    - (a) during `awman ready` under the default `PreparationPolicy::Full` (`ReadyPhase::CheckingLocalAgent`), once for the selected agent and each other repo agent discovered through `.awman/Dockerfile.<agent>`, after resolving its definition through the normal trust boundary; custom definitions without `[ping]` are skipped;
    - (b) periodically by the credential-refresh monitor's tick loop while credentialed agent sessions are live (`CredentialRefreshMonitor::tick`, which reaches the host through the `HostAgentPinger` it holds), bounded by the per-agent backoff and a per-tick timeout;
    - (c) once, time-bounded (30 seconds), as the workflow pre-step guard when a step's file-delivered credential is within the refresh threshold of expiry (`command::launch::credentials::workflow_step_guard`, called only by the workflow step factory's step launch in `commands/exec_workflow/factory.rs`). Every other launch (chat, `exec prompt`, authoring, Dockerfile audits, squad and dynamic workflow leaders) resolves credentials through `credentials::resolve`, which cannot reach the host agent; and
    - (d) at most once per workflow step, as auth-failure recovery after a step exits with an authentication error the descriptor recognizes (`recover_auth_failure`).

    **Preparation-only operations are excluded.** `awman ready --prepare-only` selects `PreparationPolicy::ImagesOnly`, which never reaches `CheckingLocalAgent`, never constructs a ping, never registers credential refresh and never runs an agent audit (`--refresh` is rejected with it). It keeps definition trust, image inspection/build/import and registry authentication, and its summary reports authentication as `not_checked`. Only an explicit `--prepare-only` selects it; ordinary `ready` and daemon session setup keep the full checks, and no code infers preparation-only intent.

    Every trigger runs the identical, unchanged ping: the prompt is hardcoded (from the `GREETINGS` table), there is no user input, no repo content, the process runs in a dedicated empty directory outside the repository (never the repo working directory), and the cheapest available model is pinned. Triggers (c) and (d) route through the same monitor/ping path as (a) and (b) — a single type, `HostAgentPinger`, now handles all four; they widen *when* the ping runs, never *what* it does. No other code path may execute an agent on the host. Any new host-side agent invocation beyond this check is a security violation.

    **Executable selection (first-party pings).** A scratch working directory does not constrain which program runs, so first-party pings resolve their executable through a dedicated installed-program resolver, never the general host-CLI lookup:
    - PATH entries that are empty, relative, or not absolute after snapshot resolution are skipped; they are never resolved against the invoking checkout or cwd.
    - Each remaining candidate is canonicalized (symlinks resolved). A candidate whose canonical path lies inside the session's canonical Git root or working directory, or inside any linked worktree of that repository, is refused; so is a symlink alias outside the checkout that resolves into it. Lookup continues with later PATH entries; only a validated installed candidate may execute.
    - The excluded roots are one set for every trigger (`ready::host_agent::ping_excluded_roots`): the session's working directory, Git root and definition root, in a named project every pinned binding root and the project setup folder, and every checkout and Git directory a launch's workspace plan mounts. `ready` and every launch's credential monitor use that one helper.
    - The canonical path chosen by the resolver is the path that is spawned (argv-only, cleared environment plus the snapshot's spawn environment). There is no fallback to an unchecked name, relative path or `cwd`-joined path.
    - A missing program and a refused program are distinct, truthful results (`not installed` / `refused: resolves inside the checkout`); neither is reported as authenticated, and neither blocks container work.
    - Custom-definition `[ping]` commands keep their own trust rule (approval of the exact definition hash and resolved path, above). First-party lookup never inherits a custom approval, and the resolver does not widen or bypass custom trust.
    - The fixed greeting, absence of task/repository content, empty private cwd, bounded timeouts, kill-on-drop cleanup, the four triggers and the `--prepare-only` exclusion are unchanged. Tests use owned fake executables and private environment snapshots; no test runs a real host provider agent.

    **aw (environment policy).** `aw` is pinged with `["aw", "-p"]` through this
    same type and only by trigger (a). It is an API-key agent: it registers no
    credential refresh, so triggers (b), (c) and (d) never reach it. No trigger is
    added, and no helper process, host `aw check`, `aw trust`, `aw init` or
    launch-time fallback exists. An empty working directory does not isolate aw:
    `AW_MANIFEST`, `AW_HOME`, the XDG base-directory variables and
    `AW_DEV_COMPONENTS` can select repository configuration or code from any
    directory. The pinger therefore applies a definition-selected environment
    policy before spawning:
    - removed from the child environment: `AW_MANIFEST`, `AW_HOME`,
      `AW_STATE_DIR`, `AW_DATA_DIR`, `AW_CACHE_DIR`, `AW_LOG_FILE`, `AW_FORK`,
      `AW_DEV_COMPONENTS`, `AW_PROGRAM_STATUS`, and `XDG_CONFIG_HOME`,
      `XDG_STATE_HOME`, `XDG_DATA_HOME`, `XDG_CACHE_HOME`. Session flags and
      overlays are never carried into the ping. What remains is the validated
      installed executable, `HOME`, `PATH` as the resolver left it, locale and
      terminal variables, and the host authentication variables the user's setup
      reads;
    - preflight, without running anything: the setup the ping will use is the
      host-owned default manifest of the active aw home (`~/.aw` when it exists,
      otherwise `~/.config/aw`), read with the bounded readers used for that
      home. The home, the manifest, its lock and its local components must all
      resolve outside the excluded roots (`ping_excluded_roots`). The check is
      made only for a self-contained manifest: one with any plugin, any process
      permission, a file grant other than `{cwd}` or `{add-dir}`, `[aw.paths]`, a
      log file, a local component outside `manifests/` or more than 64 hooks is
      declined, as is a home without a default manifest or with one that cannot be
      read safely;
    - when the preflight declines, **nothing is spawned** and it returns the
      reason. `ready` shows the check as skipped with that reason, not as a
      warning: `aw: host check skipped (hook "shell" may run programs). This does
      not affect containers.` A more permissive invocation is never substituted.
      The check is one short model request with the configured model (aw has no
      cheaper model to pin). A failure is reported as `aw: error (run aw on this
      machine to see why)`, with aw's own `AW0xxx` code after `error` when it
      printed one and nothing else of its output, not as an authentication
      failure. That aw is not installed on the host is information, not a failure,
      because containers do not need it: `aw: not installed on this machine. This
      does not affect containers.` `--prepare-only` runs none of it. Tests use an
      owned fake executable and hostile selector values.

    Do not conflate `HostAgentPinger` with `engine::daemon::DaemonSupervisor`,
    which is the only type permitted to spawn the *daemon* binary
    (`awman api start` / `awman squad start`'s detached child) — a distinct
    exception for a distinct purpose.
- **Credential delivery** — For Claude on container-class runtimes, credentials are delivered as an awman-authored, refresh-token-free credential file inside the staged settings overlay (mode `0600`, atomically replaced via `rename`); the host's own credential files and refresh tokens are never mounted into a container.
- **Native plan mode is not a filesystem boundary** — `--plan` only selects the agent's own starting mode; the guarantee that files cannot change is `--read-only-workspace`, an independent runtime mount restriction. Neither option reads the other. awman refuses (`agent_mode_conflict`) contradictory provider mode selectors, drops `OPENCODE_PERMISSION` from a plan launch, and refuses an OpenCode config it cannot inspect (symlinked, relocated, oversized, or a mount replacing an inspected file) rather than assume plan mode will hold. A route that cannot carry the mode is refused before image setup, never launched with write access instead.
- **Settings profiles** — Profile stores live under the private data home (directories `0700`, files `0600`, symlinked ancestors inside the store refused, never inside the mounted workspace). Imports and retained snapshots go through the descriptor-relative, no-follow, bounded copier; credentials, credential-bearing endpoints, executable hooks, plugins and permissive approval rules never enter a retained snapshot, and restrictive rules that cannot be kept cause refusal. For `aw` the retained set, the hook-state rule (all of it is dropped, with a message) and the metadata validation are in "aw settings profiles". Only the execution's private run tree is mounted. One OS-held lease per profile name serializes writers; liveness is decided from saved runtime resource identity, never from a free lock alone, and uncertainty leaves the profile `closing`. Profile selection and `agents profile *` are local-owner operations (UID/SID plus data-home binding), re-checked when a queued command starts; network, forwarded and relay callers cannot select a profile, even through workflow steps. Listings never expose native IDs, transcripts or host paths, and a launch that finds a profile held gets a fixed reason: runtime endpoint identities and host paths stay in the owner's record and the log.
- **Automation ownership** — Automation executions, guarded turns and credential operations are authorized by the owner-local origin (default deny for unknown, network, work-server and relay origins) and by actual possession of the terminal's `InputGrant`; neither a client-supplied argument nor a listener name grants authority. Each owned terminal accepts exactly one writer path for guarded bytes, authorization is re-evaluated at write ingress under the admission lock, and cancellation or revocation drops queued writes. The native lifecycle channel is a private `0700` directory mounted at `/awman/automation` with a per-execution 256-bit nonce; foreign nonces and non-regular or symlinked record files are protocol failures, not trusted input. Prompts, native records and results are redacted before persistence, events or transport, and task text is never logged.
- **Shared Squad tabs and workflow control (WI 0180)** — The daemon-held Squad tab set is reachable only through the engine frontend protocol on the owner-only local listener; it is never offered to a network listener, a relay or an API key beyond what those callers may already do. Viewing, workflow control and terminal input are three separate authorities (see "Authority" in `aspec/architecture/design.md`). Workflow control (dialog answers, Workflow Control Board choices, countdown dismissal, cancel, submit, tab open and close) is decided at admission from the authenticated principal, the requested access and the view scope, by one Layer 2 rule, and re-checked on every mutating frame; a client-supplied role, argument or a held terminal grant never confers it, and it never confers a terminal grant. Terminal input and resize require actual possession of that terminal's `InputGrant` through the existing grant protocol, with one holder at a time; no second ownership mechanism exists. A read-only viewer is never granted workflow control or a terminal grant. Requests without authority, for a replaced launch, or carrying a stale dialog identity are refused with a typed error and change nothing; a mutating request is applied at most once and is never retransmitted automatically after a reconnect. No frontend can end the Squad tab set or cancel a run by connecting, disconnecting or quitting. New wire fields (the Squad projection entry, the run↔tab identity, the close-grace state, verdict reasons) carry no secret: no environment values, credentials, tokens or prompts. Attachment resolves targets only through Layer 2 owners and the terminal hub and never discovers or enters runtime containers itself; an unreachable owner is an error. Output redaction, host escape filtering, replay ordering and bounded buffers apply to every viewer exactly as to the producing tab. Squad runs keep every existing isolation rule: agents run only in containers or microVMs, with the mount scope captured at task creation and never widened by a pre-set answer; pre-set answers never approve an untrusted agent definition, a repository-defined token command, a credential use or a `docker()` grant that an interactive person would have had to approve.
- **Credential material in transit** — Replacement credentials travel only as request-only secret carriers (`SecretString`/`CommandSecrets`) with a strict duplicate-rejecting decoder, bounded bodies, static error text, constant-time equality and zeroing; they are never stored, hashed for deduplication or echoed. The one exception for hashes is the recovery proof below. Metadata persisted for idempotency is non-secret and canonical. Helper payloads are written atomically through held directory descriptors with no-follow opens and hard-link/symlink rejection; a rename never counts as the agent consuming a credential. Each agent credential has one refresh owner and awman never runs a second refresher. Credential live-update and restart capabilities are withheld until real native consumption is evidenced.
- **Recovery proof of a redaction set** — The history of a lost run with a settings profile may only be published through that run's complete redaction set, which lived in the lost process. For this one use awman stores a keyed hash (HMAC-SHA256, bound to the execution) of every value in the set, before the value takes effect. It never stores a value or an encoded form of one. The run's fixed Git name and email are the exception: they are not secret, and the run's owner-only record holds them as they are, because a flag of the command can have set them.
    - **Key**: 32 random bytes, one key for each daemon data folder, in `redaction-hash.key` in that folder (0600, created on first use under a lock). It is never logged, returned by an API, mounted into a sandbox or sent anywhere. Recovery never creates it.
    - **Limit**: the key and the hashes are in the same data folder. Whoever can read both, for example in a backup, can test guesses offline. A short or guessable value can be found that way; a random API key or token cannot. Keep `redaction-hash.key` out of backups: without it the hashes say nothing, and all that is lost is the proof for runs that were interrupted before the restore.
    - **Hashes**: in the profile's owner-only `redaction/` folder, outside the run's private copy, which the guest can write. They are deleted together with that copy: when the run ends, is published, or is refused.
    - **Use**: recovery resolves the same credentials again and compares in constant time. Only if every hash is matched is the history redacted and published. If only values are missing that the caller sent with the command, the private copy stays unpublished and owner-only for at most 24 hours, and the command that resumes that conversation must send them again. In every other case (a value changed or is missing, or the key or the record is missing, replaced or unreadable) nothing is published, the copy and the hashes are deleted, and that conversation is refused with `credentials_changed`. Earlier conversations stay usable. A login that exists and cannot be read at that moment has not changed: the copy waits under the same limit.
    - **Who may refuse**: refusing destroys the history, so only a process that knows the run's credentials does it. The run's record says whether it served a command of the daemon's worker (`worker`): then it is the daemon's own recovery. Beyond that only a command that resumes the conversation, `agents profile close` and the 24-hour limit end a wait. Any other process publishes what it can prove and otherwise leaves the copy waiting under the same limit.
    - **The limit holds without the owner**: the daemon walks every profile below the data folder at its start and every ten minutes, and needs no session, repository or credential to delete an expired copy with its hashes. A profile that a command holds is cleaned after that command. Without a daemon the copy stays, owner-only, until the next daemon start or the next command that uses a profile in that repository.
    - A run is never exported without a proven set. If a value can be neither recorded nor its record removed, the run's output is withheld.
- **Builtin microVM boundary** — The builtin runtime executes untrusted agent code inside a Linux microVM. Its worker is the same awman executable re-executed in a private internal mode; the kernel and guest-agent payloads are embedded build inputs with pinned provenance and verified hashes. Runtime execution must not extract or download a host executable, firmware DSO, or helper bundle. KVM on Linux or the required Hypervisor.framework entitlement on Apple Silicon is mandatory; missing access is a clear startup error, never a host-execution or weaker-backend fallback. Explicit `builtin.builder.enabled` is an image preparation exception, owned by the Layer 1 `AgentImagePreparer`: it may invoke only the local Docker or Apple Containers CLI selected by the resolved `docker-local` (Unix socket) or `apple-local` source, reached only through the `LocalImageBuilder` build handle, and the built image is imported from that same source. Only callers whose `BuildPolicy` permits it may build. With an enabled compatible local builder, `awman ready` (`Ready`), API session setup, the `chat`/`exec prompt` launch check, workflow prerequisite solves (including dynamic workflows and worker leases), and squad evaluation compare source input hashes and may build missing or stale images, even when an older copy is installed. This follows the image freshness contract in the architecture design and WI 0163. Installed images therefore still permit read-only source metadata inspection when that builder is enabled; a failed session preparation retains the previous image with a stale-image warning so the session can repair its build inputs. Explicit `ready --build` fails on a preparation error. `ImportOnly` and `CheckOnly` policies never build or probe a builder; launches with the builder disabled or without a buildable source retain check-only behavior for installed images. These CLIs do not execute agents or start/manage VMs, and agent execution never leaves the builtin runtime; other sources never cause a host build, and a disabled builder, an incompatible source or a missing builder fails closed to normal source import rather than to another source or runtime.
- **Per-session builtin launch settings** — The builtin guest network policy, vCPU count and memory are resolved from each session's effective config at every launch (foreground and background alike), never fixed once per process, so a repo's narrowing of the global network policy applies wherever an agent for that repo runs. A repo block that would widen the global policy is a configuration error at launch. The builtin state directory is process-wide: a repo-level `builtin.stateDir` that resolves to a different directory than the process's is rejected, naming both paths, and is never silently ignored or followed.
- **Retired runtime values fail closed** — The Docker Sandboxes (`sbx`) runtime was removed; see docs/11-runtimes.md. `sbx` and `docker-sbx-experimental` are refused from every config and environment source with exit 2 before any runtime, daemon, host-agent ping or credential refresh starts, and are never mapped to another runtime. `awman config set runtime.kind <docker|apple|builtin> --global` repairs the file without constructing a runtime. Old SBX sandboxes are never discovered, adopted or deleted by awman.
- **Tool restrictions fail closed** — An agent that lacks an allowed/disallowed-tools flag is a configuration error on every available runtime (Docker, Apple Containers and builtin); a tool restriction is never silently dropped. The configured `yoloDisallowedTools` list is one: `AgentEngine` adds it to every `--yolo` launch and refuses an agent that cannot deliver it.
- **Builtin memory accounting** — The configured memory is the requested RAM allocation passed to the VMM. Guest-visible `MemTotal` reflects the platform boot layout and excludes Linux-reserved pages. The pinned x86_64 bundled-kernel layout below the MMIO gap adds low RAM and the kernel extent to that allocation. Native acceptance must bound the observed total using the pinned layout and prove that a per-launch memory increase changes guest RAM accordingly. Host memory budgeting must also cover VM overhead and concurrent sessions; guest OOM handling is not a host-process memory limit.

- **Private runtime state** — Builtin state, worker control sockets, locks, logs, and writable disk images live under a user-private runtime directory with restrictive permissions and collision-safe ownership. Unix socket paths must fit the platform limit; configuration must leave room for derived paths. Do not use predictable world-writable socket locations or place credentials in worker argv, logs, or persistent runtime metadata.
- **Builtin catalog upgrades** — A builtin state directory created by an older awman is upgraded in place only from an allowlist of known protocol versions. The previous catalog is backed up (`db.pre-<protocol>`, with a manifest of its files, published atomically under an exclusively claimed name, never overwritten) before any change, copied without following symlinks (descriptor-relative traversal), and synced before anything depends on it. On failure, sandbox files moved aside during the upgrade are put back and the catalog is restored through a journalled restore; a backup that does not match its manifest is never restored. The upgrade is refused while the older awman's sandbox lifecycle locks, image leases or image-import lock are held, and it keeps the leases and the import lock until it ends, so an older awman cannot launch, import or remove an image underneath it. Unversioned, newer, or unknown catalogs are never modified, and there is no downgrade.
- **Image provenance and source isolation** — Image acquisition uses an explicit typed source (`registry`, `docker-local`, `apple-local`, or `archive`), platform selection, and content digests. A source daemon or registry is used only to acquire an image; execution uses the imported local image. Never scrape private daemon storage or resolve a source against another source kind. Unsupported or blocked source adapters fail explicitly; there is no implicit fallback to another source or runtime. The Apple store is reached only through the in-process XPC bridge (`engine::oci::apple_store`), which pins exact service releases (version and commit) before any image route, has the helper write only into awman's private leased staging directory, and accepts only a single-link regular file owned by the user before normal validation.
- **Published default agent images** — awman publishes agent images on `ghcr.io/prettysmartdev/` for the agents that `ci/agent-images.toml` clears. They contain no credential, token, proxy or CA setting, and agent images run as the non-root user `awman` without `sudo` or a password; the exact bytes are checked for this when they are built and again by the job that pushes them. The credential check has limits: it searches the image configuration and, in every layer, the folders a build writes to, not Debian's own files or the text of files over 1 MiB. Authentication stays with the user, as for a locally built image. Each image has build provenance and each platform an SBOM attestation, and version tags are never moved by awman. The registry does not enforce that, so user documentation recommends pinning by digest. awman never selects a published image by itself; a repository or global setting, or a Dockerfile, must name it.
- **macOS code signing (ad-hoc)** — Hypervisor.framework requires the `com.apple.security.hypervisor` entitlement, which only a code signature can carry. The released Apple Silicon binary is ad-hoc signed with exactly the entitlements in `packaging/macos/awman.entitlements`; `com.apple.security.cs.disable-library-validation` is deliberately absent because awman loads no dynamic library. An ad-hoc signature proves integrity since signing, not origin: users verify the published SHA-256. It is not Developer ID signed or notarized, so quarantined downloads are blocked by Gatekeeper and background (launchd) processes' folder-access grants do not survive upgrades; both are documented for users.
- **Unsafe code boundary** — The awman library is `#![forbid(unsafe_code)]`. Unsafe code lives only in the `awman-host-shims` workspace crate: the builtin worker's descriptor probe, the embedded version marker, and the macOS libxpc transport (`crates/awman-host-shims/src/apple_xpc.rs`). The CLI owns the single awman binary and connects those safe shim interfaces to the engine through a safe adapter; shims may import only awman's Layer 0 constants. The transport uses only public libxpc/libSystem symbols and one capture-free global block. It extracts, loads and spawns nothing.
- **Opt-in Docker socket bridge** — The builtin runtime does not expose a host Docker socket. If a future builtin bridge is implemented, it must require an explicit user opt-in, mount only the selected socket at the documented guest path, and receive its own threat review and integration gate. The existing host Docker bridge (the `docker()` overlay, see [The `docker()` host-control grant](#the-docker-host-control-grant)) remains a Docker CLI-backend-only exception and stays off by default. As defense in depth, the builtin driver's spec check (`SandboxSpec::check`) refuses any mount whose host path is not a regular file or directory before a VM is created, so a Unix socket, FIFO, or device node — the Docker socket included — can never be shared into a guest through an overlay or other mount.
- **Builtin guest network policy** — Policy enforcement belongs in the SDK host-side worker stack. Guest traffic must obey configured destinations, DNS, host-port and resource boundaries without TLS interception, ambient proxy inheritance or a host helper. Repo settings may only narrow the global ceiling. The explicit `strict_sni` mode keeps strict checking enabled and admits end-to-end TLS only when visible ClientHello SNI matches an allowed name and that exact name has a DNS binding to the destination IP. Missing/unlisted SNI, missing bindings and sibling-name bindings cannot authorize a name-based TLS flow. Host-side SDK tests exercise a real TLS handshake and denied requests before upstream connection. This boundary does not inspect encrypted HTTP `Host`/`:authority`, domain fronting behind an allowed service, or ECH inner names; an allowed outer SNI establishes only that outer name. Name rules admit TCP only, preventing cached DNS from authorizing UDP/QUIC. Native guest denied-egress, positive-control and isolation tests pass on Apple Silicon (WI 0123); host-side tests alone do not prove guest packet routing, and Linux guests are verified in WI 0124. See the [WI 0121 evidence register](../review-notes/0121-evidence-register.md).
- Never mount any directory to any Docker container other than the current directory. If any parent directories are a Git repo root, the aspec CLI will prompt the user if the mounted directory should be limited to the current CWD or can be expanded to the Git repo root. Follow this instruction for every single container launched. A session in a named project (WI 0045) mounts, instead of that one directory, each repository root that was individually authorized for the project, under the rules in [Projects](#projects-wi-0045) below. The prohibition on broad mounts is unchanged: a parent directory, a common ancestor of several repositories, the awman home and the projects directory are never mounted, for any number of repositories and on every runtime.
  - **Explicit case — session worktrees.** `chat` and `exec prompt` with `--branch`, `--pr` or `--worktree` mount a linked worktree of the *same* repository as the working tree, plus the protected view of that repository's common Git directory defined in [Worktree Git metadata protection](#worktree-git-metadata-protection-wi-0148) (a linked worktree's history lives there; the directory is never mounted read-write as a whole). No parent directory is mounted. The worktree must be verified as a registered linked worktree of the invoking repository before it is mounted, and a runtime that cannot mount the extra Git directory refuses the launch rather than starting with a dangling pointer. The selectors exist only on the local CLI/TUI frontends; the API refuses them, so remote callers cannot choose a host directory to mount. All configuration (repo config, trust, agents, overlays, the Dockerfile used to infer the container `HOME`, and the base directory for relative overlay host paths) is read from the invoking checkout, never from the worktree's contents. Host `ls-remote`/`fetch` for these selectors runs against the user's repository config, which agents can write, so it refuses repository-scoped (local or worktree) transport programs and credential sources (`core.sshCommand`, `core.gitProxy`, `core.askPass`, `credential.*helper`, `remote.*.vcs|uploadpack|receivepack|proxy`, `http.*` proxy/TLS/cookie/resolve settings), pins the remote's upload/receive-pack programs, runs SSH with `BatchMode=yes` unless the user chose an SSH command in their environment or global config, and is bounded by a timeout. The `gh` lookup names the `github.com` host so an ambient `GH_HOST` cannot redirect it.
- **API working-directory allowlist.** A `local` API session may mount only (1) an exact `--workdirs`/`api.workDirs` entry, or (2) a *direct child* of a `--workdir-root`/`api.workDirRoots` entry whose git root is the child itself (`git rev-parse --show-toplevel` equals the child) and whose `.git` is a real directory, not a pointer file or symlink. The requested path is canonicalized (symlinks resolved) before either rule is applied, and roots are canonicalized again at every request. Rule 2's conditions keep the mounted tree inside the allowlist: the API mounts the session's git root, a non-repository child would resolve to an enclosing repository above the root, and a linked-worktree child would pull its main repository's `.git` into the container. A root that is a git repository or lies inside one is refused at startup and rechecked at request time; other discovery failures fail closed. Grandchildren of a root are refused at request time. Exact workdir mounts must not contain a root (or an ancestor of it), so agents cannot rename or replace other sessions' checkout directories. Workflow commands retain the session's resolved root rather than rereading writable `core.worktree`. Linked-worktree overlays come from the invoking repository's common Git directory only after verifying both the checkout pointer and administrative backlink; stale registrations and replacement symlinks do not establish ownership. Host Git disables hooks, fsmonitor, signing, automatic maintenance, and configured external content drivers (filters, diff commands/textconv and merge drivers), and does not read system Git configuration. Refusals name the failed rule and return HTTP 403.
  - **Sanctioned exception — the Docker socket.** The typed, zero-argument
    `docker()` overlay (`--overlay 'docker()'`) mounts the host's
    `docker.sock` into the container (`/var/run/docker.sock` on Unix, an
    `npipe` on Windows) alongside the mounts above, so a container that
    needs to drive Docker itself (e.g. an agent building or running images
    as part of its task) can reach the host daemon. This is a deliberate,
    opt-in widening of what the container can reach beyond its filesystem
    mount: a socket, not a directory, off by default, on the Docker backend
    only. `docker.rs`'s `allow_docker` argv builder is the only place this
    mount is constructed, and the typed grant is the only thing that sets
    it. Who may grant it, its refusals, its warning and its effect on mount
    containment are specified in
    [The `docker()` host-control grant](#the-docker-host-control-grant).
- **Mount authority (WI 0078, A01).** Admission produces a typed Layer 0 `MountAuthority { root, git_dirs, source }` and the launch may never exceed it. A named-project launch holds one authority per binding (and one of source `ProjectSetup` for the setup folder); each rule below applies to each of them, with `/workspace/repos/<slug>` in place of `/workspace`. `root` is the canonical directory the caller is authorized to mount at `/workspace`; `git_dirs` lists the canonical auxiliary Git directories (a linked worktree's main `.git`) that were verified for it; `source` is one of `LocalInvocation` (CLI/TUI: the cwd, or the Git root the user confirmed), `ExactWorkdir`, `WorkdirRootChild`, `RemoteClone` (awman-owned clone under the API root) or `VerifiedWorktree`.
  - An exact `workDirs` entry authorizes exactly that directory. If the requested directory is not its own Git root (it lies inside an enclosing checkout, or its `.git` is a pointer file or symlink), admission refuses with HTTP 403 and rule `exact_workdir_not_git_root`, naming the enclosing root the operator would have to allowlist explicitly. A directory with no enclosing repository keeps working as a non-Git workdir. The parent is never mounted, and an interactive confirmation never widens an API caller's allowlist; noninteractive callers fail closed.
  - `SessionCreatePlan` carries the authority into `SessionSetup`; a session opened with an explicit authority must resolve its mount root to `authority.root` or setup fails. The authority is persisted with the session row (`sessions.mount_authority`, versioned JSON).
  - Restore re-evaluates the current allowlist: a saved authority is an upper bound, not a grant. A session whose authority is absent (rows written before this contract), no longer granted, or no longer canonicalizes to the same path is not launchable: commands are refused with `mount_authority_revalidation_required`; nothing is inferred from the saved workdir or from Git discovery. `RemoteClone` authorities are re-derived only from the awman-owned clone path under the API root.
  - Immediately before every runtime create (first launch, retry and recovery alike) the engine canonicalizes the final workspace mount and every auxiliary Git mount again: the workspace host path must equal `authority.root` and each Git mount must be listed in `git_dirs` (or lie inside `authority.root`). Any difference, including a symlink or directory replaced after admission and a root derived from writable `core.worktree`, refuses the launch with `EngineError::MountOutsideAuthority` before any container or VM exists. Code that re-roots a session (worktrees, lease workspaces) derives a new authority through a named, verifying constructor; it never edits the root in place.

## Projects (WI 0045)

**Revised after adversarial review.**

The following rules refine the project contract below:

- Every repository, auxiliary Git directory and setup source is checked against protected roots
  in both containment directions. A verified Git backlink is not permission to mount a trust store.
  Validate the complete mount union, including host aliases: a read-only source cannot be mounted
  writable at another guest path. Dedicated context/output/credential constructors retain only
  their exact existing scope grants; generic overlays never inherit the setup exception. Reject
  global config/data/trust stores configured inside the selected project folder.
  `ssh()` retains its typed read-only grant for exactly the session owner's `~/.ssh` at the
  container user's `~/.ssh`; parsing and collection must keep it distinct from `dir()` so a
  repository-provided directory overlay cannot borrow that credential exception. A symlinked
  `.ssh` source or an alias into awman's config/data home does not receive the grant.
- Host reads of live agent-editable setup must use held no-follow directory/file handles, regular
  file checks, bounded reads and identity verification, including Windows reparse protection.
  Check-then-open is insufficient. Refuse multiply linked protected setup inputs and special files.
  Configuration validation, approval and hashing use the same bytes. Builds consume the verified
  recipe/context snapshot; a secure hash followed by a fresh unsafe path read is insufficient.
  On Docker and Apple Containers, every image build of a session image pass
  (`prepare_session_images`: launches, workflow steps, squad tasks) and of a setup-image pass
  (`ready`, `init`, `project setup`) reads its project and agent recipes once, hashes those
  bytes and builds a private staged copy of exactly them (`StagedBuild`), labelled with that
  hash; neither pass hashes one read and hands the build CLI the live recipe. The same holds
  for the builtin runtime's local-builder source builds (base and agent, including a
  project-owned root's) and for a worker lease's content-keyed project and agent images, whose
  checkout recipes are read as agent-writable setup (`SessionImageInputs::confined`: bounded,
  regular files, never through a link). A builder never labels a build by re-reading its
  recipe.
  Every recipe host read (preview and provisioning of generated recipes, readiness hashes,
  refreshes, staged builds, `ready --refresh`'s customised-Dockerfile check) goes through one
  reader, `image_freshness::RecipeReader`, for every root. A repository is mounted read-write
  into its agents' containers, so its recipes and links are agent-writable too. The reader opens
  each recipe and both of its ignore files (the root `.dockerignore` and
  `<recipe>.dockerignore`) through `DirBuildContext::open_file`: a held root, no-follow on every
  component, reparse points refused on Windows, regular files only (a FIFO, device or
  directory is never opened), at most 1 MiB; a refusal is `ImageRecipeUnusable`, whose text
  never carries file contents. A project-owned setup folder and a worker lease's checkout
  follow no link at all (a link in a parent component such as
  `runtime.dockerfile = "link/Dockerfile"` is refused, not just a linked final file). A
  repository follows a link only when it resolves lexically to a path inside the canonical
  repository root; that path is then opened no-follow, so a link swapped in after resolution is
  refused, and a link (or a configured path) out of the root is refused, never read. The lease
  path reads its agent recipes through the same reader on the blocking pool.
  Each recipe read resolves its root once (`RecipeReader::context_root`): a repository's root is
  canonicalized (a link above the checkout, such as macOS's `/tmp` or a linked workspace folder,
  is resolved; nothing below the root is followed by that step), and a project-owned or lease
  root is used as given, with no link followed anywhere in its path. The recipe's `COPY`/`ADD`
  sources are hashed below that resolved root, through the same held no-follow reads, and the
  build is sent exactly that directory as its context, so the inputs label describes the
  context that was built. awman's default project template is hashed and staged through the
  same reader.
  The ignore policy is part of the same single read: both ignore files are read with the
  recipe, those bytes are what the inputs hash covers, and the effective policy (the
  recipe-specific one, else the root's, else empty) is always written beside the staged copy
  as `<staged>.dockerignore`, so the builder never reads a live ignore file that could have
  changed after hashing. Only BuildKit reads a Dockerfile-specific ignore file, so awman's own
  builds always use BuildKit: every Docker build command sets `DOCKER_BUILDKIT=1` over the
  user's environment (a user's `DOCKER_BUILDKIT=0` never reaches it), the builtin local builder
  builds through `docker buildx build`, and a Docker CLI that cannot use BuildKit refuses the
  build with `BuildKitUnavailable` (naming the Docker Buildx fix) instead of falling back to
  the classic builder, which would apply the live context-root `.dockerignore`. Apple's
  `container build` always builds with BuildKit.
  Guest links do not grant host access; host readers never follow a link out of the setup root.
- Approval binds UUID, canonical folder identity, metadata digest and authorizing principal/scope.
  Every typed edit requires an approved base and reauthorizes the entire result; a rename cannot
  approve an agent-added binding. Only explicit local-owner approval may accept an unapproved base.
  Approval-map updates use a store-wide lock. Store lock order is lifecycle, catalogue, project,
  approval. Writes to metadata/settings refuse while a writable setup mount is leased: advisory
  revision locks do not serialize an agent's raw writes. Unstable reads/approvals refuse or retry.
  Noncooperating external editors are not promised filesystem compare-and-swap serialization.
- Visibility and context access require caller-specific project authorization, not UUID existence.
  Project/context reads filter unauthorized state; writes require a typed action grant. All observer
  roles, including native secondaries, are denied new project mutations and context writes.
- Effective config merge rejects project metadata even from programmatically constructed overrides.
  All mounted-repo restrictive policies apply in either setup mode, plus project/task narrowing.
  The trusted-prerequisite ceiling API remains trusted-only; ordinary last-wins merging cannot
  implement restrictive intersection. Malformed policies and explicit process state-dir mismatches
  refuse launch. Revalidation may revoke/narrow a resumed run but cannot widen its admitted grant.
- Named-project `--plan` and read-only runs clamp every repo, auxiliary Git directory, setup mount,
  and project/repo context to read-only. Default retains the existing native-plan distinction and
  writable context contract. Check cross-scope aliases after permission deduplication.
- Persist authoritative named-project run plans, config/definition snapshots, checkpoints and
  cleanup ownership only in a private invocation-ID store outside all mounts. Agent-visible state
  is untrusted. Reuse validates original filesystem identities and current authorization; paths and
  serialized authorities alone are not grants. Launch images by immutable runtime object ID/digest,
  never by a mutable tag on retry. A missing image/snapshot refuses, with no silent rebuild or repin.
- Queue admission freezes a target-owned snapshot. Remote admission tokens bind target revision,
  metadata/binding digest and setup choice as well as IDs; identical binding IDs with changed roots
  are not equivalent. Client paths/authorities never become mount grants.
- Per-container mount/options, cwd, additional directories and prompt use one validated launch view
  bound to membership, pin and run ID. Missing pins or a different named project's plan refuse.
  CLI directory flags do not prove ACP peer support; unsupported delivery refuses before tasks.
- Prompt labels/paths use a shared bounded JSON encoder, escaping Markdown/HTML delimiters and
  rejecting control/bidi formatting characters. Data is explicitly marked untrusted and is never
  executable prompt or shell syntax. Escaping does not prove immunity to semantic prompt injection;
  filesystem and authorization enforcement never depend on model compliance.
- Deletion needs an exclusive cross-process lifecycle lease covering sessions, queued jobs and runs;
  caller-provided counts cannot establish safety. Unreconciled crashed leases block deletion.

A named project binds several repositories or working directories and may own its setup files.
Project membership is organization, not authorization: it never grants filesystem access by itself.

### Individually authorized roots

- Every binding is authorized on its own, by the same rule a single-directory session would use for
  that directory: the local owner's confirmed directory or Git root (CLI/TUI), or the API
  working-directory allowlist / an awman-owned clone
  (API and remote). The mount scope of a binding (its Git root, or exactly that directory) is an
  explicit, stored choice; a directory inside a Git repository is never widened to the repository
  root, or to any parent, without that choice.
- Bindings whose canonical roots are identical (including through symlinks), nested in one another,
  two checkouts of one repository (shared Git common directory), or a submodule checkout are
  refused. Protected locations (the home deny-list, the awman config and data homes, the projects
  directory, and anything containing or contained in them) cannot be bound.
- Each binding carries its own `MountAuthority`. The launch plan mounts each binding's exact
  authorized directory (or a verified linked worktree of it) at `/workspace/repos/<slug>`. No host
  directory is mounted at `/workspace`, `/workspace/repos` or any ancestor of a repository
  destination: those exist only as a namespace inside the container.
- Authorization is repeated when it is used. Every invocation re-canonicalizes and re-authorizes
  every binding when it pins the project, and the engine checks every mount source (each
  repository, each auxiliary Git directory against the binding that owns it, and the setup folder)
  against its authority and pinned on-disk identity immediately before every runtime create —
  first launch, retry and recovery alike. One refused or missing mount refuses the whole launch;
  awman never starts with a subset on its own. The only reduced set is one a workflow entry
  selects explicitly with `repos` (below), and it still requires every binding to pass these
  checks.
- A user overlay, context mount, output mount or agent-settings mount whose container path equals,
  contains or lies inside a project mount is refused, so nothing can hide or replace a repository
  or the setup folder. A read-only run mounts **every** repository and the setup folder read-only;
  a writable overlay overlapping any of them or their Git directories is refused.
- A runtime that cannot mount the complete selected set refuses the launch before any agent starts
  with a capability error. A `repos`
  selection of one repository does not turn a project launch into a single-workspace launch: the
  capability requirement is unchanged. Reuse keys and labels
  of project launches include the project ID and a digest of its bindings, so a persistent
  VM or container can never be reused with a different workspace.
- Remote and queued execution carries identifiers plus a target-owned admission/snapshot token (never client paths). The
  executing daemon resolves its own stored project with that ID under its own authorization and
  fails preflight when it is absent, unapproved or has different bindings. A client-supplied path is
  never a mount source, and incomplete provisioning aborts, removing only what that attempt created.

### Project metadata approval

A project's `project` section decides what may be mounted and where setup comes from, and in
project-owned mode the file holding it is writable by agents. The section is therefore
authoritative only while its digest matches a host-side approval record that awman writes when the
user creates, edits or explicitly approves the project. The approval store is a private file in the
awman data home (mode `0600`, atomic writes, never inside a project folder, never mounted); a
malformed or unsafe store approves nothing. A project whose metadata no longer matches is shown but
cannot launch, and approving it re-validates and re-authorizes every binding first. Approval is a
local-owner action: an API key and a read-only observer cannot approve.
On Unix, before committing a new project awman tightens an existing owner-owned, real data home
to owner-only permissions and checks that the approval store can be read and locked. Links and
foreign-owned homes are refused. A failed approval removes only the exact project just created;
an approval-cleanup failure during deletion keeps or restores the visible project folder instead
of leaving a hidden tombstone.

### The `/awman/project` setup mount

This is the one sanctioned case of mounting part of the awman home into a container.

- Only in project-owned setup mode, the selected project's folder
  `<config home>/projects/<dir name>/` is mounted at `/awman/project` in every container launched
  for that project. It is read-write in normal runs and read-only in planning/read-only runs.
- Exactly that folder is mounted: never the awman home, the projects directory, another project's
  folder, global configuration, the trust or approval stores, credentials or the data home. The
  folder must be a real directory (not a symlink) that canonicalizes to a direct child of the
  canonical projects directory with the stored directory name; this is checked when the plan is
  resolved and again before each runtime create. General-purpose overlay and settings-mount paths
  keep refusing the awman home and now also the projects directory; the setup mount is created only
  by the launch plan's dedicated constructor.
- Files in the folder are agent-writable input. Host-side readers (configuration loading, image
  build contexts, definition and workflow discovery) read them anchored to the folder without
  following symbolic links, and refuse a linked `config.json`, Dockerfile or `.awman` entry, so a
  link planted by an agent cannot make the host read or build from another location.
- Edits made through the mount persist and are used only by later, validated configuration loads
  and explicitly requested or policy-permitted image builds. They never change the settings, image
  or mounts of an invocation that is already running.
- A remote launch must have the same persistent folder on the daemon that runs the container, or
  it fails preflight; a client path or a temporary copy does not satisfy this.

### Trust of agent-editable setup

- The project settings layer has repository-level trust, the same as `.awman/config.json` in a
  mounted checkout. It cannot contain global-only keys, cannot define work-item providers or
  credential `allow` policy, and can only narrow narrowing-only policies. Project metadata cannot
  be supplied through a repository or global file, the environment or `--set`.
- Choosing project-owned setup, or a particular primary, never bypasses a mounted repository's
  restrictive policy: the narrowing-only policies of every mounted repository are applied to every
  launch of the project, and an unsatisfiable combination is a preflight error.
- Custom agent definitions and the Dockerfiles they reference keep requiring approval of their
  exact content hash, keyed to the setup root (the project folder in project-owned mode). A
  definition or Dockerfile edited through `/awman/project` is untrusted again until re-approved.
  Divergent headerless agent Dockerfiles keep their warning on every use.
- A custom agent's approved source (its definition and any companion `image.dockerfile`) is
  separate from the effective recipe an image is built from, which is always
  `<setup root>/.awman/Dockerfile.<agent>` (`/awman/project/.awman/Dockerfile.<agent>` in a
  project-owned launch). The source keeps its approval for the exact bytes, its hash
  revalidation when the recipe is rendered and its no-follow, contained reads. It is never a
  mount source and its location never has to be inside the setup root, so an approved global
  definition is usable with project-owned setup. The global definition directory is never
  mounted, and its host path never appears in a prompt: prompts carry guest paths only. The
  setup mount stays confined to the setup root, and the effective recipe is read through the
  setup root's confined reader.
- Project-owned image builds use the project folder as the only build context. Repository code is
  never part of it, and the awman home or a common parent is never a build context.
- The Dockerfile refresh agent offered at project creation runs only inside the configured
  container runtime, through the shared `init` audit flow. It adds no host-agent execution path and
  no `HostAgentPinger` trigger, and is never started implicitly for an unattended caller.

### Project context and prompts

- `context(project)` mounts only `<context home>/project/<project id>/`, selected by the
  invocation's pinned project ID. It is never resolved from UI selection, never aliases repository
  or global context, and is refused outside a named project. Secondary repositories' contexts are
  mounted at distinct `/awman/context/repos/<slug>` paths; two context stores are never overlaid on
  one path, and two projects sharing a repository share only that repository's context.
- The project section of the system prompt is generated by awman from the launch plan. Project
  names, slugs and paths are rendered as inert, delimited data; control characters are rejected and
  lengths are bounded, to keep metadata structurally separate from instructions; authorization remains independent of model behavior. It contains container paths
  only: no host path and no credential.
- Read-only observers may inspect project state. Creating, editing, approving, deleting or
  selecting a project and opening a tab in one are refused for them by the same check that already
  protects other instance mutations.

### Approved baseline and approval review (WI 0118)

- The private approval record stores, for each project, the digest **and the canonical metadata
  bytes that digest covers** (`ProjectMetadata::canonical_bytes`: key-sorted JSON without
  insignificant whitespace). Both are written in the same atomic, locked store update that records
  the approval; a record never carries a baseline that does not hash to its digest. Reading a
  baseline re-hashes the bytes and refuses a mismatch or unparsable bytes: a damaged store yields no
  baseline and no diff, never a guessed one.
- The baseline is the only "before" side of a binding diff. The project file is agent-writable and
  is never used as its own history. The diff is a Layer 2 read model computed against a freshly
  verified current record: added, removed and moved roots, slug, mount scope, primary and setup
  source changes, plus the complete current binding list with canonical roots (so a symlink or
  reparse change, a shared Git common directory and a nested or submodule root are visible).
- **Legacy records.** An approval written before this contract has a digest and no baseline. It
  keeps approving unchanged metadata exactly as before. When that metadata changes, review states
  `previous binding details unavailable` and shows every current binding; it never presents an
  empty or invented diff. The next explicit approval records a baseline.
- Approval remains an explicit local-owner action that re-validates and re-authorizes every
  binding. A typed edit, a rename, an editor save or an agent's write never approves an unapproved
  base. Approval review, like approval, is owner-only: `GET /v1/projects/{id}/approval` is refused
  to API keys.

### Project editor batch save (WI 0118)

The project editor (TUI, CLI, HTTP) edits through one typed candidate/preview/save
operation over the existing project operations and config service.

- A **candidate** is the complete intended result (name, the whole repository list with mount
  scopes, primary, setup source, and ordinary project-config changes) plus the **opening revision**
  the editor started from. Preview and save take the same value.
- **Whole-candidate validation.** Preview and save validate the entire candidate and re-authorize
  every resulting binding and every restrictive setting for the calling principal, exactly as
  creation does. Issues are reported per field. Preview writes nothing.
- **Compare-and-swap, one write.** Save takes the existing locks and leases in the existing order
  (lifecycle, catalogue, project, approval), compares the opening revision with the current file,
  authorizes the exact in-memory candidate, and only then publishes the one project file with a
  single atomic rename and records its approval, or writes nothing. No reader ever observes a
  candidate whose authorization is still pending. A settings-only candidate (unchanged metadata
  digest) leaves the approval record untouched; for a metadata change, a stop between the file
  and the approval write leaves the changed metadata unapproved (`NeedsApproval`), which fails
  closed and is repaired by an explicit, reviewed approval. There is
  no per-section write and no partial save. A stale revision, a validation or authorization issue,
  an unapproved base, or a live writable-setup lease refuses the whole candidate, leaves the file
  and the approval record unchanged, and returns the issues with a fresh baseline. The frontend
  keeps the draft; nothing is merged automatically against changed authority.
- **Owner-only fields.** Ordinary project-config changes require owner-local authority, like
  `config set --project`. A candidate from an API key that carries any config change is
  refused as a whole; its metadata part is not applied either. Approval and deletion are not part
  of a candidate at all. Project metadata (`project.*`) is never reachable through the config part,
  and config changes obey the project layer's trust limits (no global-only keys, narrowing only).
- **Action projection.** Layer 2 states, per project and caller, which management actions are
  available and why not (`ProjectActionProjection`). Frontends render controls and key hints only
  from it and treat a missing action as unavailable. The projection is presentation data: every
  operation re-checks authority when it runs, and an owner-only action has no disabled-but-callable
  path for other callers. Observers read filtered state and can save nothing. A writable setup
  lease blocks preview/save, not editing the local draft; action hints distinguish those states.

### Target-issued admission (WI 0118)

A queued or remote named-project job runs only under an admission the executing target issued
(`POST /v1/projects/{id}/admissions`, worker feature).

- **Issue.** The target authenticates the caller, authorizes every binding against its own roots
  and stored project, requires local-owner approval or adoption when the approving principal
  differs from the caller, prepares and inspects the complete agent/image pool and context
  identities, and seals a versioned private run snapshot. The request carries job intent only; a
  client path, authority, image or configuration value is rejected, not ignored.
- **Token.** 256 bits from the operating system's CSPRNG, opaque, returned once in the issuing
  response. The target stores only its SHA-256 in private admission state outside every mount and
  compares in constant time. A token never appears in logs, errors, events, process arguments,
  environment variables or persisted job specifications other than as that hash.
- **Binding.** One admission is bound to one target, one authenticated caller, one run ID and at
  most one queued job, together with the sealed project revision, metadata digest, binding digest
  and setup identity. Presenting it to another target, as another caller, or for another run or
  job is refused.
- **Expiry and consumption.** An admission that has not started expires 24 hours after issue or at
  an earlier queue deadline supplied at issue; a deadline never extends the lifetime. An expired
  job needs a new admission. Creating the job consumes the enqueue right, so a replay cannot create
  a second job. After start, only a recorded retry or restart of the same run may reference the
  admission, and only until terminal completion and owned cleanup.
- **Recheck.** At dequeue, restart, retry and immediately before container launch the target loads
  the snapshot and verifies: snapshot version; target, revision, binding and setup identities; the
  current principal and revocation policy; source on-disk identities; frozen configuration and
  definitions; the immutable image; and the complete mount union. The mount-union validator
  classifies every resolved container option field exhaustively (a new field fails to compile until
  classified) and accepts an engine-owned mount only at exactly a guarded path. At launch the target
  policy is the intersection of the configuration on disk and the live configuration the job was
  dequeued under, so a narrowing in either is honored. Current security may **narrow or
  revoke** an admitted run. It never silently widens it, re-pins an image or re-reads live project
  configuration. A daemon restart between enqueue and execution never replays a job whose outcome
  is uncertain.
- **Refusals.** Forged, unknown, replayed, expired, revoked and mismatched tokens and changed
  sources or images fail before any agent starts, with stable codes that do not echo the token.
  Custom definitions without frozen delivery and secret values without provider references are
  refused at issue until those deliveries exist. Windows named projects and WSP project leases remain refused. Frontend selection and client paths grant nothing.
- **Journal.** Lookups (including every queued job's dequeue) never rewrite the journal; a journal
  over 16 MiB is refused, never truncated or reset. Terminal, revoked and expired-unstarted records
  are pruned 7 days after they stop being usable, with their private run state. Revocation applies
  only to an issued, enqueued or started admission, records who revoked it and when, and never
  rewrites a terminal record; a started run is refused at its next checkpoint. Storage failures are
  reported with a fixed message (HTTP 500), never raw private paths.

### Secondary repository publication (WI 0118)

- Automatic merge, push and pull-request creation apply to the primary repository only.
- A workflow publishing step may name another bound repository with a stable selector. The
  selector is not authority.
- Publishing a secondary needs a **per-binding grant**: one binding, one normalized remote, the
  allowed operations (push, pull request) and that repository's own credential. Layer 2 admits
  each explicit action after checking the binding's current remote against the granted one, the
  operation, and the grant; a missing, mismatched or denied grant leaves the repository unpublished
  and reports its retained checkout.
- The primary repository's token or key is never used for a secondary, as a default or as a retry.
  Each credential reaches only the step container for its own repository under the existing
  workflow-grant rules above.
- Grants are ephemeral command state and are rechecked on resume. Publication state is recorded
  per repository: a push of an unchanged head and a pull request that already exists are no-ops,
  pushes are never forced, and a dirty retained checkout is not published.
- A step's `publication` block (`remote` and `token_env`) is a request for the owner's separate
  consent, never authority. It is denied for unattended and non-owner runs, asked anew on resume,
  and a prerequisite token `use=deny` still restricts it. Only HTTPS token-environment grants are
  supported; SSH and token-command references are refused. The variable must be dedicated to
  publication (its name ends in `_PUBLISH_TOKEN`), so workflow content can never name an unrelated
  process secret. A request in a workflow generated by a dynamic leader agent is refused. The
  consent prompt names the destination host and remote as well as the variable. A step without its
  own `publication` block is never published, and a remembered owner decision never stands in for
  this run's consent (it is not keyed by project or workflow).
- Each binding's remote URLs are captured with its Git metadata layout before the first agent runs
  (including a dynamic leader). Publication requires the current remote to equal the captured one,
  so an agent that rewrites a writable checkout's `remote.<name>.url` cannot choose where a granted
  credential is sent.
- An explicit pull request is created against the granted repository only (`gh --repo` and
  `GH_REPO` derived from the granted HTTPS remote). Only an *open* pull request for the branch
  counts as existing; a merged or closed one does not, and a new one is opened.
- `WorkflowEngine` owns step state and `GitEngine` the Git mechanics; no frontend calls Git.
- A secondary `push_branch` or `create_pull_request` entry without its own `publication` block is
  refused when the workflow is validated, before prerequisites, worktrees or agents; the run-time
  denial above remains as a second check. A `repos` selection never removes a publication target:
  the entry's `repo` must be in its `repos`, so the publishing container mounts exactly the
  repository it publishes (and whatever else the entry lists), and receives only that binding's
  credential.
- Outcomes are per binding and independent. A denied or failed publication changes no other
  repository's outcome, is never retried with another credential, and leaves that checkout
  retained and reported. Cancellation cleanup has no grants and publishes nothing.

### Per-step repository mount scope (WI 0119)

A workflow entry (agent step, setup or teardown entry) may list `repos`, the bound repositories
mounted for its containers. It is a narrowing request from repository-trust content; it can only
remove mounts.

- **Authority is not narrowed.** Every binding is still canonicalized, authorized and
  identity-checked when the project is pinned and immediately before every runtime create,
  whether or not the entry mounts it. A binding that fails refuses the launch even when omitted.
- **One narrowed view.** Layer 0 derives the entry's view from the invocation plan: the selected
  repositories at their unchanged `/workspace/repos/<slug>` paths, their auxiliary Git
  directories, the working directory, and access. Mount options, the prompt's project section,
  additional-directory delivery and repository contexts are all computed from that view. The
  engine's final mount check uses the view as the exact expected set, so a mount under
  `/workspace/repos` that the view does not contain is refused.
- **No re-entry.** For every binding the view omits, the final mount union may not contain a
  mount whose canonical host path equals, contains or lies inside that binding's source root, its
  run checkout or its Git directories. This covers `dir()` overlays from any layer, CLI overlays,
  context and output mounts, agent-settings mounts and a second workspace mount. User overlays are
  checked against source roots when the workflow is validated and the complete union is checked
  again before each runtime create. An omitted repository's `/awman/context/repos/<slug>` (or the
  primary's `/awman/context/repo`) is not mounted.
- **Read-only is per view.** A read-only step or `--plan` clamps every repository the view mounts
  and the setup mount; the writable-alias rule applies to the narrowed union.
- **Selection errors fail closed** before prerequisites, worktrees and containers: empty,
  duplicate or unknown slugs, `repos` outside a named project, and a working-directory repository
  outside the set. The dynamic leader always has the full set; a generated workflow's `repos` is
  validated like a hand-written one and returned to the leader on error.
- **Stable across the run.** The selection is part of the hashed workflow definition and of the
  cancellation-cleanup record. Retries, `on_failure` agents, resumed steps and cleanup containers
  use the entry's own set; an `on_failure` agent never gets more than the entry it repairs.
- **Not an isolation claim beyond mounts.** `repos` removes filesystem access to omitted
  checkouts. It does not change network policy, credentials or what a mounted repository's own
  content can reference.

### Work-item candidate lookup in a named project (WI 0119)

A named-project workflow resolves a repository-unspecified work-item reference by inspecting each
bound repository's work-item source (and the project-owned source). This is host-side reading on
behalf of the invoking user, before any container exists.

- **Narrow configuration exception.** From a repository that is not the effective source awman
  reads only `workItems.source`, `workItems.dir` and `workItems.github.repository` of its repository config file, with
  repository-level trust. It never merges that repository's agents, overlays, runtime, credential
  or policy settings, and an HTTP provider or tracker credential can still come only from trusted
  global configuration and the process environment. A sibling repository can therefore choose
  *which of the already trusted sources* it points at, never define a new endpoint or receive a
  credential it could not already be sent.
- **Confinement.** Local candidates are read with the existing no-follow, regular-file, bounded
  reader, confined to the owning binding's root (or the project folder). The effective source's
  local directory defaults to the primary root in either setup mode; an explicit absolute
  project directory may select the project folder. A project override inside the primary root
  is confined to that authorized root, regardless of which file supplied the setting. A `workItems.dir` that
  resolves outside that root, a symlinked directory or file, and a path that changes identity
  between listing and reading are errors for that source, not a fallback to another one.
- **Only authorized bindings.** Lookup uses the invocation's pinned, authorized bindings. A
  binding removed or renamed after the pin is not consulted and a `repo:<slug>:` reference to it
  is an unknown-slug error.
- **No leakage.** Candidate rows, ambiguity errors, logs and API results carry labels, kinds,
  redacted identities and sanitized titles only. Work-item bodies, URL userinfo, queries and
  fragments never appear. Provider errors are reported through the existing redacting error
  types.
- **Failures are not absence.** An unavailable source cannot make a partial match look unique.
  Prerequisite review may explicitly select a verified candidate after showing the failed sources;
  unattended/check-only runs must supply an exact scoped reference. With no verified candidate,
  lookup fails. A provider's ambiguous not-found/no-access response follows the same rule.
- **No silent choice.** Several candidates are decided by a person in the prerequisite review or
  fail the run. Work-item ambiguity appears as an unmet check in the full startup summary;
  Continue resolves that choice before credential questions in the same prerequisite flow.
  Cancelling either dialog stops before image preparation or worktree allocation.
  The choice is frozen: content and hash are captured once, delivered to containers
  from a private read-only file, and the stored identity (key and source id, which distinguish
  equal numbers from different bindings) is verified on resume.

### Crash-lease reconciliation (WI 0118)

A crashed process can leave a project lifecycle marker. One-shot `clean` leaves these markers
in place throughout discovery and removal. Other startup paths and project mutations or
deletions require the following proof before automatic marker removal.

- Reconciliation holds the marker's owner lock and an exclusive launch-exclusion lock:
  the setup lock for a writable-setup marker, otherwise the lifecycle lock. Idle tabs may
  retain lifecycle leases during writable-setup recovery; a live or newly launching writer
  cannot acquire its setup lease while the proof is collected.
- **Owner absence** is proven by taking the marker's owner lock and finding the recorded session
  absent from live instance state: no instance whose owner lock is held lists it as a member tab.
  A held lock, a live record, unreadable instance state or an ambiguous owner is not proof. Other
  owner kinds hold their lock for their whole lifetime and have no other live state.
- **Runtime absence** is proven by the runtime answering that no container or VM exists with the
  label `awman.project=<project id>` (a superset of the marker's own containers). Inspection goes
  through `AgentRuntimeEngine` capability methods; Layer 2 never matches a concrete backend.
- A launching lease records the runtime **endpoint identity** (`project_runtime_endpoint`; for
  Docker the daemon ID; for builtin the canonical state directory and its device/inode identity)
  in its marker. Builtin inspection includes all owners and stopped sandboxes in that catalog;
  a catalog error is not an absence proof. Runtime absence is accepted only from that same endpoint: a
  different runtime, Docker context or `DOCKER_HOST`, or a launching marker with no recorded
  endpoint, is `RuntimeUnqueryable`. Startup reconciles every project under this rule.
- Recovery is owner-local: only local-owner project operations and startup reconcile. API-key
  and observer callers never remove markers or inspect the runtime.
- The exact marker that was examined is removed only when both proofs hold and the marker on disk
  is unchanged. An unreachable runtime, a runtime without the inspection capability, a live
  container, a changed marker or an ambiguous owner leaves the marker in place with a recovery
  hint, and deletion stays blocked.
- A caller-supplied count, a stale label on its own, an elapsed time or a frontend's view of open
  tabs never authorizes removal. Normal recovery needs no manual file deletion.

### Generated and edited checkout names

Readable, configurable and user-editable names (see `aspec/architecture/design.md`,
"Repository checkout naming") change what a branch or worktree is called, never what awman is
authorized to mount, publish or delete.

- **A name is not authority.** Ownership, resume, publication, merge-back and deletion are decided
  from recorded allocations, run leases and the existing ownership checks (registered linked
  worktree of the authorized repository, recorded branch, creation commit). No code path treats a
  prefix such as `awman/`, a matching readable name or a matching folder name as proof that awman
  or this run owns a branch or directory. The naming configuration can therefore never widen
  deletion, recreation or publication authority.
- **Leaf containment.** A generated or edited worktree name is exactly one normal path component
  joined to the repository-key parent `~/.awman/worktrees/<dirname>-<hash8>/` of an authorized
  repository. Separators, `.`/`..`, absolute paths, drive or UNC prefixes, control characters,
  leading `-` or `.`, trailing `.` or space, `.lock` endings and reserved device names are refused.
  The configured prefix separator `/` is encoded, never turned into directory nesting. Before
  creation the engine resolves the parent, refuses a symlinked or reparse-point leaf, and verifies
  that the destination is a direct child of that parent. Editing a name cannot change the parent,
  the mount scope or the set of authorized roots.
- **Refs.** Generated and edited branches must pass the production branch validator (literal branch
  name, no option-like or checkout-shorthand spelling, unchanged by `git check-ref-format
  --branch`) before any Git command receives them. They are always passed as arguments after the
  options they belong to, never interpolated into a shell command.
- **Explicit values are validated, not rewritten.** A user-edited name, an explicit branch, a
  pull-request head name and a configured prefix are either accepted as written or refused with the
  field, repository or configuration key and layer. awman does not silently repair, slugify,
  re-prefix or replace them, so what the user reviewed is what is created and later published.
- **Collisions never grant reuse.** A candidate that matches an existing ref (including
  directory/file conflicts and names differing only in case), a registered worktree or an existing
  path is unavailable. Allocation never attaches to, resets, force-updates or deletes the existing
  branch and never writes into the existing directory; creation is exclusive and serialized per
  repository. A failed availability query fails the operation instead of being read as "free".
- **No ambient discovery.** awman does not search for, adopt, migrate or resume branches or
  worktrees by historical or alternative spellings. Work from earlier versions is opened only by
  the explicit `--branch` and `--worktree` selectors, which keep their repository-ownership
  verification.
- **Review before side effects.** The naming review and editor run on read-only planning data.
  Opening, using or leaving them writes no configuration, credential, image, repository or lease
  state and starts no container; the host-agent rule and its single `HostAgentPinger` exception are
  unaffected. A dismissed dialog or a dropped relay is a cancellation, never an acceptance.
- **Private records.** Allocation records live in `<data home>/worktree-allocations/` (directories
  0700, files 0600, written atomically, one lock per repository key). They hold repository paths,
  branch names and internal owner identities, never credentials or work-item content, and are not
  mounted into any container. Internal IDs remain in these records, state keys, lease directories,
  the repository-key parent and private refs (`refs/awman/pull-heads/…`); they do not appear in a
  generated branch name or worktree leaf.
- **Metadata is untrusted input.** Titles and identifiers come from issue providers and work
  servers. Only ASCII letters and digits of a title, and an identifier that passes the
  human-identifier rule, can reach a name; everything is length-bounded before validation.

### Prelaunch worktree cleanup and project skills (WI 0118)

- Session-worktree preparation records every worktree a launch attempt creates. Until the run or
  container owns the checkouts, a cancelled or failed prelaunch removes only worktrees that this
  attempt created and that are clean, at their creation commit and unused. Pre-existing, resumed,
  dirty, committed or used worktrees are never removed; kept paths and cleanup failures are
  reported. Postlaunch finalization is unchanged.
- This cleanup applies to named-project launches; Default sessions keep their worktrees. A launch
  that adopts an existing session or workflow worktree records that in private data
  (`<data home>/worktree-adoptions/`, mode 0600, one lock shared with check-and-remove). The
  creating attempt treats an adopted worktree, or a record it cannot prove absent, as used.
  Older adoption evidence is dropped only inside the same locked step that creates the worktree,
  and only while its path is absent, so a launch that lost the creation race never erases another
  launch's adoption. A launch that cannot durably record its adoption is refused. Removal is
  `git worktree remove` without `--force`; the branch is deleted only if this attempt created it,
  no worktree has it checked out, and an atomic expected-old-value ref deletion
  (`update-ref -d <ref> <creation commit>`) succeeds; a moved branch is kept. A new worktree that
  cannot be verified after creation is kept and named, never force-removed. In `exec workflow`, ownership transfers
  when the first container (setup, leader or step) starts; a paused run keeps its checkouts.
- **Skill collisions never block.** On every route, including Default sessions, named projects,
  workflows, squads and queued jobs, a collision never blocks or delays a launch, asks for
  approval, changes admission, or changes success or exit status. It is at most a `Warning`
  through the user message sink. A collision requires distinct sources sharing an effective
  directory-based skill name, without YAML-name parsing or new case folding; folder presence alone
  is insufficient. Skill delivery never masks,
  creates, renames or removes repository folders. Agents may discover skills in mounted sibling
  repositories. Independent unsafe-read, invalid-mount and capability errors remain in force.
- A project launch selects exactly one setup skill source: `<project>/.awman/skills` for
  project-owned setup, or one folder of the primary repository chosen by the setup-source order
  below. Global library skills are resolved separately with the documented precedence. A sibling
  repository is never *selected* as a skill source, and a missing directory never falls back to
  one; the agent may still discover a sibling's skills by itself. Discovery and delivery use the same resolved set, read with the held, no-follow, bounded
  readers above; an unsupported required delivery mode is refused or reported, never silently
  dropped.
- **Setup-source order for primary-repository setup.** No folder name is authoritative. The
  candidates are, in order: the folder named by the `skills.setupDir` setting when it is set;
  then the launched agent's declared repository skill folders (`repo_skill_discovery`), in their
  declared order; then `.agents/skills`. The first candidate that exists as a real directory
  below the primary repository root is the selected source, even if empty. A candidate
  that is a link, is not a directory, or is reached through a link is never followed and never
  selected: it is named in a warning and the next candidate is tried. A `skills.setupDir` that
  does not exist is named in a diagnostic and the order continues. Additional candidates alone
  do not constitute collisions; an overlap is reported only when a candidate is in the agent's
  discovery inventory. The selection is made per launched agent, so two agents in
  one project may select different folders. `skills.setupDir` is a normalised relative path
  (non-empty, no `.` or `..` component, not absolute, no backslash or control character). It is
  ordinary configuration: primary-repository configuration overrides project configuration,
  which overrides global configuration. It
  is ignored for project-owned setup and outside named projects.
- Selected setup skills are delivered automatically; global skills only through `skill(*)` or
  explicit names. Every skill, library skills included, is delivered at the agent's native depth
  under its own name (`<native>/<skill>/SKILL.md`, the only depth agents discover), so two
  delivered skills cannot keep one name. The winner is decided in this order, and every loser is
  named in a warning with the winner:
  1. a selected setup skill replaces the whole same-named global or library skill, including its
     helpers;
  2. a skill named exactly (`skill(NAME)` or `skill(LIBRARY/SKILL)`) wins over one that arrives
     in bulk (`skill(*)` or a whole `skill(LIBRARY)`);
  3. a hand-authored global skill wins over a library skill, and over a whole library whose
     name it shares (`skill(LIBRARY/SKILL)` still reaches that library);
  4. between two library skills, the library whose name sorts first wins.

  The same skill reached twice from one source is not a collision. The verified bytes of the
  winners are staged into one private read-only directory mounted at the agent's native skills
  path. The launch that mounts it owns that directory and it is removed when the launch releases
  it; the overlay engine keeps no copy. Default sessions mount each delivered skill read-only at
  `<native>/<skill>` from the canonical path its confinement check approved: the global skills
  directory for a hand-authored skill, the library's own directory for a library skill (a link out
  of it refuses the launch). In Default sessions `skill(*)` mounts each hand-authored skill;
  in named projects it also resolves the skills of pulled libraries. Neither mode mounts the
  managed `.library` tree itself: library skills are delivered individually at native depth.
  Mounts are emitted parent-first, so a skill inside the agent's settings copy is
  never hidden by it.
- A skill awman delivers wins over a same-named skill in the agent's own configured skills
  directory (the native home path, for example `settings.skills_dir`). In a Default session the
  delivered skill is mounted over that name in the private settings copy; in a named project the
  host's native skill directories are not copied at all. Either way the host skill is named in a
  warning that says it was replaced for this session. Host settings are never written.
- An agent with no native skills directory cannot receive skills. A launch that names skills
  explicitly (`skill(...)` or skill names) for such an agent is refused with
  `skill_delivery_unsupported`, because the request cannot be honoured. Automatically selected
  setup skills are not a request: they are not delivered, a warning names the folder and the
  definition field that would deliver them (`settings.skills_dir`), and the launch goes ahead.
  `skill_delivery_unsupported` is a capability code only; it is never raised for a collision or
  for a skill folder found in a repository.
  An empty `skill(*)` request needs no native directory; in a named project, automatically
  selected setup skills alone still follow the warning rule even alongside `skill(*)`.
  A request that names skills for an agent with no native skills directory is refused at
  admission, before any image is prepared, and the refusal names the requested skill and
  `settings.skills_dir`.
- A skill mount exists only when there are skills to deliver. A named project with an empty
  resolved set stages no carrier and mounts nothing at the native skills path, even when a
  setup skill folder exists; an empty mount never blocks a launch and never removes anything
  from the settings copy.
- Project creation, setup, readiness and ordinary launch never create `.awman/skills`.
  Authoring creates directories lazily; existing content is not deleted or migrated. A planned
  or selected path is an authoring destination, not evidence of an active source: missing,
  empty and skill-less trees have no deliverable skills without `<name>/SKILL.md`. Delivery
  uses verified names, origins and files, without bypassing unsafe selected content. Independent
  global and library overlays may still deliver skills and produce real collisions.
- Host settings delivery uses one bounded, private, no-follow copy path for every
  container-class runtime and frontend, including setup/audit launches. Each built-in
  definition positively selects its configuration, policy, customizations and permitted
  credential files. Unknown host entries are not settings: exclude them before inspection
  or traversal, rather than maintaining runtime filename exclusions. Never mount live
  host settings as a fallback or silently replace unreadable policy with empty settings.
  Selected symlinks, special files, hard links, entries another user owns and a selection
  over its copy budget refuse the launch. Files a container can write (a repository's selected skills) are
  pinned only in an awman-owned directory, never beside the source; where pinning needs one
  filesystem (macOS `linkat` into `<data home>/tmp`), a repository on another volume is
  refused with the fix rather than read unpinned.
  Claude credentials remain excluded at every depth; only the existing access-token
  materializer may plant them. Antigravity credentials use its existing secret provider.
  Cursor still receives no host settings/auth; OpenCode 2 receives configuration only,
  never the host credential database. A custom definition selects its entire approved
  settings directory, or, when it sets `settings.host_paths`, exactly the listed files and
  subtrees of it. The list is part of the approved definition bytes (changing it requires
  approval again) and is shown in the approval review. Entries are validated like other
  definition paths (relative to `settings.host_dir`, normalised, no `.` or `..`, no absolute or
  drive-qualified path, no backslash or control character, not on the host directory
  deny-list, no duplicate or nested entries) and are literal: there are no patterns. Selection
  runs before traversal: an unselected entry is never opened, inspected or counted, so
  unselected history, links or sockets do not affect a launch. The same selection decides
  which ancestors must be directories; a file occupying such an ancestor is refused
  without reading it. Custom-agent admission validates selected input before image
  preparation without staging it, and staging rechecks the mutable source.
  Selection is shared by staging, session-storage seeding and queued admission.
  Everything selected keeps the copy
  budgets and every file check; a selected link, special file, hard link, foreign-owned
  entry or over-budget tree still refuses the launch, naming the entry and the remedy (remove
  it, or select a narrower path). awman never guesses a provider's layout, never truncates a
  selected tree, and unknown content inside a selected subtree must fail validation, not be
  guessed to be runtime state. Copies never write back to the host.
- Host settings copy budgets and exclusions are explicit, finite configuration
  (`agents.hostSettings.*`, `design.md` "Host settings delivery"), never a way around the copy
  contract:
  - **Budgets are ceilings, not approvals.** The byte budget defaults to 128 MiB and the entry
    budget to 5,000, per settings root; both are always finite (at most 64 GiB and 1,000,000
    entries) and there is no unlimited value. Raising one changes only how much may be copied.
    Link, special-file, hard-link, ownership, credential, deny-list, protected-directory and
    platform refusals are unchanged at any budget, and a budget failure is never used to report
    or recover from one of them. Each attempt validates the source again; a budget approved
    after an inventory authorizes nothing that a later check refuses.
  - **Exclusions only narrow.** An exclusion is a literal, validated HOME-relative path at or
    below one of the launched agent's declared settings roots. It is applied as selection,
    before the entry is opened, inspected, counted or traversed, so an excluded link, socket or
    oversized tree cannot affect the launch and is never read. It cannot select anything the
    definition (or an approved `settings.host_paths` list) did not, cannot undo a mandatory
    credential or deny-list exclusion, and does not suppress generated credential or trust
    material, delivered project skills or launch-policy validation of the resulting settings.
    An exclusion may remove plugins, credentials or restrictive rules (including `deny` rules)
    from the copy: it is the user's explicit choice, every surface that proposes one says so,
    and awman never proposes, preselects or applies one because of a name or a size.
  - **Complete or refused.** Every entry that remains selected is copied in full or the launch
    is refused. There is no truncation, no omission of oversized files, no automatic deletion
    of host data and no live host mount, on any path including recovery. A failed, unstable,
    cancelled or out-of-space copy leaves no partial settings tree: staging is private, owned
    by a guard and removed, and bytes from a failed attempt never remain in an accepted copy.
  - **Streaming keeps the stable-file contract.** A large file is copied with a fixed working
    buffer and the same checks as the buffered reader: no-follow open relative to a held
    directory, regular file, same device and inode, owned by the host user, singly linked,
    and unchanged size and times after the transfer, with the same bounded rereads. The bytes
    written are verified against the size checked.
  - **Diagnostics read metadata only.** The size inventory uses the same selection and
    no-follow traversal as the copy, never opens file contents, never visits an excluded entry,
    is bounded in entries, depth, output and time, and reports lower bounds as such. Paths are
    shown with control characters replaced. Reports and suggested commands never contain file
    contents, credentials, environment values or prompt text.
  - **Decisions need authority.** Only an explicit answer or explicit effective configuration
    raises a budget or excludes a path. `--yes`, yolo, agent auto-approval and unattended
    defaults do not; without a decision the launch fails with `host_settings_budget_exceeded`
    (exit 2) and does not wait for input. Configuration is written only by the local owner,
    only to the file they chose, and only the per-agent host-settings keys. A remote, pushed or
    queued caller cannot supply `agents.hostSettings.*` overrides, cannot save configuration
    through recovery, and cannot use an exclusion or a budget to gain host-settings delivery
    that frozen-input admission refuses: admission and revalidation use the policy resolved
    from the owner's frozen effective configuration. The host that performs the copy evaluates
    the policy; an interactive choice never creates a second read of host files elsewhere.
  - **Repository trust.** These keys have repository-level trust, like `agents.flags`: a repo
    or project file may raise a budget or exclude a host path for launches in that repository.
    Effective configuration output shows the value and the layer that set it.
- Agent settings remain writable directory mounts so atomic config replacement
  works. A selected read-only skills directory may nest inside an owned private
  settings directory through a typed, exact mount-pair exception; arbitrary
  overlapping mounts remain refused. Never split settings into file mounts to
  deliver skills. A named project's skills destination that equals or contains
  the settings directory cannot be mounted without hiding the writable
  settings; when there are skills to deliver, that launch is refused before
  image preparation with `skill_destination_conflict`, naming both paths and
  suggesting a separate or nested `settings.skills_dir`. A carrier staged for a
  launch that is then refused is removed with the refusal; no pending staging
  directory survives it. Startup folder trust is seeded only for the invocation's
  actual cwd, repository roots and setup directory, through the agent's declared
  native mechanism. This trust never changes tool approval or mount permissions,
  and never writes to host settings. Claude's global config lives inside its
  private `CLAUDE_CONFIG_DIR`; profile snapshots retain their canonical layout.
  Empty private settings storage and launch-derived trust contain no host
  configuration; queued admission still refuses unfrozen provider settings.
- For named projects exclude replaced host skill subtrees before copying, including
  nested native skill paths. Default sessions retain native skills. The exclusion covers a
  skills directory strictly inside the settings directory. A `settings.skills_dir` equal to
  the settings directory, or containing it, does not turn the settings into a skill
  directory: the selected settings are still copied, and a definition that must keep host
  skills out of such a layout lists its configuration in `settings.host_paths` or uses a
  nested skills directory. Explicit profile run
  trees already have their own settings/history contract: never re-copy their history
  through a settings/skill byte budget when composing mounts for project skills.
- A home-directory skill mount does not control what an agent CLI discovers inside a mounted
  repository, and awman does not try to. Each agent definition may declare the
  repository-relative skill directories its CLI scans (`repo_skill_discovery`, separate from its
  home `skills_mount`). Built-in definitions declare theirs; a custom definition declares them in
  `settings.repo_skill_discovery`. Entries are validated like other definition paths
  (normalised, relative, no `.` or `..`, no link followed), and the field is part of the
  definition bytes, so changing it invalidates existing approval like any other definition edit,
  under the normal definition trust rules. The
  declaration is used for three things only: the setup-source order, delivery, and precise
  warnings. It is never used to hide a folder. A definition that declares nothing is checked
  against awman's list of known conventions, for warnings only.
- **Repository discovery inventory.** Before a launch awman lists the skill folders the agent
  can discover: each declared (or known-convention) directory, and the agent's native skills
  path, below every mounted repository root and below each directory from a repository root down
  to the launch's working directory. The actual run checkouts (worktrees) are inspected, not only
  the admitted originals. The inventory is read once, with held, no-follow, bounded readers; it
  takes skill names only and never opens a skill's files. A path that is a link or not a real
  directory is never followed and is reported by path alone. The inventory is not sealed and not
  re-read at the final backend check: a folder that appears later is simply not reported, and
  nothing about it refuses or delays the launch. It applies whether or not the definition has a
  home skills directory and whether or not anything is delivered.
  - Compare delivered names with discovered names in each repository. A populated folder,
    missing or empty selected source, or an unselected candidate alone is not a collision.
    The selected primary source at its repository path or mapped worktree is the same source,
    not a collision. Discovery does not deliver repository skills or create a project source;
    no repository-to-repository scanner is required. Native settings collisions require actual
    same-named skills, not empty child directories.
  - In a Default session, where the repository is not a setup source, a warning is produced only
    when a delivered `skill(...)` name is also found in a discovered folder.
  - awman cannot control the CLI's own precedence between a delivered skill and one the CLI
    discovers in a repository. The warning names both paths and says that the agent's own
    precedence decides, or names the winner when the agent's rule is known. An explicitly passed
    skill has no guaranteed precedence over a repository skill, and the warning says so.

  Selected skills are still delivered from the frozen home carrier. Primary and secondary
  repositories may contain skills, but awman selects only the one setup source and never merges
  another repository's skills into what it delivers.
  Custom ACP delivery uses the same selected source, the same warnings and the same project
  roots/context delivery as stdio. Adapters without project roots/context delivery, and runtimes
  without project mounts, remain capability refusals.
- **Skill warnings.** For each named-project agent launch, aggregate all observed collision
  records into exactly one `Warning` UserMessage, prefixed `skill collision:`, before agent start
  through the shared sink. Group all names and affected sources, paths and repository labels;
  state the awman-resolved winner or that the agent's own precedence decides for repository
  discovery, with applicable remedies once per group. Never suggest `skills.setupDir` for
  project-owned setup. Deterministically deduplicate source/name identities without dropping
  observed collisions. CLI stderr, TUI and API events receive the same report; stdout/JSON is
  unchanged. Separate launches, including workflow steps, have separate aggregates. Diagnostics
  for missing configured paths, unsafe paths, incomplete inventories and missing capabilities
  are not labelled `skill collision:`. Incomplete advisory inventory never blocks or claims
  exhaustive absence of collisions. Reports contain no skill bodies, secrets or unsanitized
  control characters.
- Queued (target-admitted) jobs retain `refuse_unfrozen_skills` and have no frozen skill delivery: a selected skills directory refuses
  admission, and one that appears later refuses dequeue and launch. The selected directory is the
  one the setup-source order gives for an admitted agent. This is a delivery rule, not a
  collision rule: repository discovery and any actual skill collision never refuse admission,
  dequeue or launch.
- `edit` and `new` in a named project resolve and authorize the bindings, definition and Dockerfile
  trust, the writable setup lease, runtime capability and the agent launch before any local seed or
  remote draft is created, and write only under the admitted setup root.

Builtin image-import validation applies to the selected image. Before invoking
Microsandbox's load-all archive API, awman projects the archive to exactly that
image and the requested awman tag. Unselected images, layers and extra tags are
not passed to the SDK. Config and layer blobs remain byte-identical; rewriting
outer selection metadata does not flatten the root filesystem. Acquisition
cache references retain their own identity and source metadata even when their
archive bytes are shared.

## Workspace exclusions

`workspace.excludedDirs` and `workspace.excludedFiles` restrict the live
workspace view at the selected mount roots. They do not change agent
host-settings copies (`agents.hostSettings.overrides.<agent>.exclude`),
Git ignore rules, Git history or image build inputs. Content already in
images or history can still be available. A separately granted `docker()`
can create other host mounts. Ordinary edits outside excluded paths,
including to manifests and lockfiles, remain live under the admitted access.

- **Scope.** Apply [the additive order](design.md#workspace-exclusions)
  per selected mount, global → owning repository → project → environment
  → `--set`, including secondary repositories in both setup modes. Silently
  drop unmatched global entries before conflicts and capability checks.
  Never inspect omitted checkouts for matches. All-binding authorization and
  identity checks still apply. Only a verified absence counts as a missing
  path. An unsafe link, inaccessible component or kind mismatch is an error.
- **Paths.** Before joining, reject empty entries or components, absolute
  or drive-qualified paths, `.`, `..`, ambiguous separators, glob syntax,
  control characters and protected Git targets including `.git`. Require
  directory ancestors and the declared leaf type where present. Check
  components relative to the authorized root without following symlinks
  or reparse points. Pin identities and recheck the root, ancestors, target
  and expected absence immediately before every create. Account for host
  case aliases. Refuse ambiguous identities, unsafe replacements and
  collisions with protected Git or project mounts.
- **Overlay authority.** Compare the normalized source and destination of
  each directory mapping with applicable exclusions in both containment
  directions. Only an explicit `-o`/`--overlay` or equivalent direct launch
  request overrides the conflicting portion for that launch. An inherited
  overlay is dropped instead, even across configuration files. Warn once
  per conflict through the launch sink with the path, sources and outcome.
  A surviving overlay still needs its own authority. Never grant access to
  omitted repositories, relax read-only access or bypass Git, setup,
  credential, control-path or other mount guards.
- **Exact enforcement.** Check the final union, including aliases and
  guest-only mounts. The exclusion plan authorizes only its exact engine-owned
  children, with matching private source, destination, owner and access.
  Existing protected Git exceptions retain their own checks. Render parents
  before children. No other mount may
  expose or cover a remaining exclusion. Read-only launches show an empty
  read-only directory or an absent file that cannot be created.
- **No host changes.** Never rename, move (even temporarily), delete,
  truncate, chmod or chown host content to implement exclusions. Never let
  a runtime create missing target names or parents in the checkout. An
  explicit repository or project rule still applies when absent. Require
  a view that supplies missing paths privately or refuse. A file must fail
  a guest existence check and permit private creation when writable. A
  zero-byte placeholder fails this contract.
- **Lifetime.** Allocate fresh empty storage outside the checkout for each
  container and target. No seeding from the host or image and no write-back.
  Never walk, copy or index the excluded tree for setup or cleanup. Apple
  Containers and builtin require guest-local backing. Only processes in the
  same live container share writes. Prefer runtime reclamation on exit.
  For managed storage, clean up failed creation and teardown after success,
  failure, cancellation or forced stop. Reclaim verified orphans after a
  crash without reattaching them. Never clean up inside a checkout.
  Reuse requires a matching effective plan, verified live container and
  storage ownership. A retry or recovery creating a container starts empty.
- **Qualification.** Require real-runtime evidence for each backend,
  platform, kind, access mode and target-presence combination advertised.
  Test unprivileged install, clean and reinstall, isolation, source sharing
  and reclamation. On Apple, verify the backing and compare host-share opens
  and retained host VM descriptors under the same workload. Report hangs,
  timeouts and crashes separately. Before any setup or agent execution,
  refuse an unenforceable plan with runtime, path and reason. Never expose
  the host path, widen access or substitute another runtime as a fallback.

## Worktree Git metadata protection (WI 0148)

awman uses read-only mounts to guard the links and administrative paths
that connect the selected checkout to the main checkout and to sibling
worktrees. This is best-effort protection for both Git commands and raw
filesystem operations. The table below describes the intended permissions
while the mounts remain in place. awman installs no command
wrapper, filters no Git subcommand, changes no host permission or ownership,
locks no host worktree, rewrites no host back-pointer, and runs no metadata
health check, repair or reconstruction, at launch, between steps or at
teardown.

There is one live host Git state. The selected checkout stays directly
bind-mounted with any workspace exclusions enforced over it. Staging
and commits made in the container are the host's
index, objects and refs and are visible to host Git immediately. No private
Git repository, copied Git state, publication step or synchronization
service exists for agent work.

### What is protected

| Path or state | Selected checkout is the main checkout | Selected checkout is a linked worktree |
|---|---|---|
| Checkout source files outside workspace exclusions | Read-write (or the requested read-only access) | Same |
| Selected checkout's own `HEAD`, index, per-worktree refs and reflogs, operation state (merge, rebase, bisect, sequencer), present or absent | Writable (they are the common directory's root entries) | Writable (its own administrative directory) |
| The common `worktrees` registry: its directory entry, every registration name, every sibling administrative directory and everything inside them, including registrations the host adds later | Readable, not writable, not removable, not renamable, not replaceable | Same |
| The selected linked checkout's `.git` pointer and its `gitdir` / `commondir` linkage entries | Not applicable | Readable; the entries cannot be written, unlinked, renamed or replaced |
| The common Git directory's own directory entry (`.git`) | Cannot be renamed or replaced through the workspace | Cannot be renamed or replaced (it is the root of a read-only view) |
| Main checkout administration: `HEAD`, index, `logs/HEAD`, operation state, present or absent | Own state: writable | Readable, not writable; absent names cannot be created |
| Repository configuration, hooks, `info/`, `packed-refs` and other common-root entries | Writable | Readable, not writable (see restrictions) |
| Shared object database, shared refs and their reflogs | Writable | Writable |
| Main or sibling working directories that are not part of the selected mount | Never mounted; a backlink naming a host path never authorizes a mount | Same |

The classification is by role in the supported Git layout, never by a
filename prefix. The layout (`data::git_layout::ProtectedGitLayout`) is
derived on the host from the invoking repository and the existing ownership
verification (`validate_worktree_owner`); contents a guest wrote never
choose a mount source. It is built independently for each authorized
repository of a named project, and the existing rule refusing two bindings
that share a common directory is unchanged.

### How it is enforced

Docker, Apple Containers and builtin request the following nested mounts for
writable checkouts. Preserve live staging and commits. Isolation of other
worktrees is best effort, including on filesystems that allow aliases, during
host maintenance and in guests with mount privileges. Support for requesting
the layout is distinct from proof that a particular runtime enforces it.
Keep the read-only policy and refuse missing or invalid mount plans.

- **Linked checkout.** The common Git directory is mounted read-only, as a
  live directory view, at its host-absolute path. Only these children are
  mounted read-write on top of it: the shared stores (`objects`, `refs`,
  `logs/refs`, and `reftable` or `lfs` where the repository has them) and
  the selected checkout's own administrative directory. Inside that
  writable directory the `gitdir` and `commondir` entries, and in the
  workspace the checkout's `.git` pointer, are separate read-only mounts,
  so the names cannot be unlinked, renamed or replaced through those mounts.
  If the guest workspace path differs from the verified host checkout path,
  mount the same pointer file read-only at the verified path too. This lets
  Git follow the registration's backlink during pruning without exposing
  another working directory. A lost read-only mount can expose its writable
  parent, so protection depends on the mounts staying in place.
- **Main checkout.** `.git` lies inside the writable workspace mount. Its
  directory entry is pinned by a mount of its own, and the registry is a
  read-only live directory mount on top of it. When the registry directory
  does not exist at launch, awman creates the empty `worktrees` directory
  once so that the protection has something to attach to; it creates no
  registration and never removes the directory.
- **Live registry.** The registry is one directory mount, not a list of
  per-sibling masks, so a sibling the host registers after launch is
  covered without polling.
- **Read-only runs.** A read-only workspace mounts the common directory
  read-only with no writable children; protection never grants a write.
- **Exact typed exception.** These nested mounts overlap the workspace and
  one another by design. The project layout check and the final mount-union
  check admit them only through the plan's own exact pairs (source,
  destination, access and owning repository all equal to the plan). A
  `dir()` overlay, context, output, settings or any other mount cannot
  borrow the exception, and any such mount whose canonical host path
  equals, contains or lies inside a common Git directory, an administrative
  directory or a selected checkout's `.git` is refused as a writable or
  readable alias of protected metadata. Mount authority, the protected-root
  rules and the omitted-repository rules are unchanged and still apply to
  every mount source of the plan immediately before each runtime create.
- **No fallback to the old mount.** A runtime or layout that cannot express
  the plan refuses before any agent starts, with an error naming the
  runtime or layout. A linked checkout never receives a writable mount of
  the whole common directory. A runtime that cannot nest mounts refuses a
  checkout whose Git common directory would be writable in the guest. A
  Windows host cannot spell a linked worktree's host-absolute Git path in a
  Linux guest: Default workflow agents there keep running without Git
  metadata (nothing is exposed), and named-project linked checkouts stay
  refused.
- **Reuse.** The plan has a version and an identity digest, carried as a
  container label and in persisted launch records. A container or record
  without the current identity is never reused or resumed: the launch
  refuses and names stopping or recreating the owned container. The
  checkout is retained and no Git metadata is migrated or repaired. For a
  main checkout the identity includes the registry directory's on-disk
  identity, so a container whose registry mount no longer matches the
  host's registry is recreated at its next launch.

### Last-resort hiding

Hiding sibling registrations from the guest (an empty read-only directory
over the registry, with only the selected checkout's own administrative
directory mounted inside it) is specified as a last resort for a runtime
that cannot provide the live read-only view. It is **not enabled on any
runtime**. It makes `git worktree list` incomplete and removes Git's
knowledge that a sibling has a branch checked out, which weakens a sibling
safeguard; enabling it for a runtime needs an explicit user decision and
documentation of that effect. Until then such a runtime refuses. A hidden
view never deletes or rewrites host registrations, never exposes a writable
registry path, and never replaces the selected checkout's live Git state.

### Accepted restrictions

Filesystem permissions decide what a Git command may do; nothing is
filtered by name.

- `git worktree add`, `remove`, `move`, `prune`, `repair`, `lock` and
  `unlock` that would change the shared registry or protected linkage fail
  in the container. An agent cannot create linked worktrees of the host
  repository. Repositories and clones the agent initializes inside its own
  writable space, and their worktrees, are unaffected.
- Explicit `git gc` and `git reflog expire --all` fail because they touch
  sibling administration. Automatic maintenance after a commit or fetch
  fails without failing the commit or fetch.
- In a linked checkout the common directory's root is read-only, so
  operations that lock-and-rename a root entry fail: writing repository
  configuration (`git config`, `git remote add`, upstream tracking set by
  `git push -u` or `git checkout -b <new> <remote>/<branch>`), deleting or
  renaming a ref (`git branch -d`/`-m`, `git tag -d`, dropping the last
  stash, `git fetch --prune`, `git bisect reset`) and `git pack-refs`, with
  the default files ref format; changing a shallow boundary; initializing
  submodules. Status, diff, log, add, reset, commit, branch creation,
  switch, merge, rebase, stash push and apply, fetch, pull and push work
  (`git stash pop` applies the change but cannot drop the last entry). A main
  checkout session has none of these root restrictions.
- For writable linked sessions, expose the selected checkout's verified
  `.git` pointer read-only at its canonical host path too, unless the workspace
  already uses that path. Git can then follow the backlink during pruning
  without treating its own live registration as stale. This grants no new
  host directory. A recursive deletion can still damage the selected
  checkout's own writable files.

### What is not guaranteed

- **Shared history.** Objects and shared refs stay writable for ordinary
  Git. An agent can corrupt or delete shared objects, branches, tags and
  their reflogs, including a branch a sibling has checked out. This
  protection does not isolate history.
- **The selected checkout.** An agent can damage its own source files,
  index, `HEAD` and operation state. Agents that share one writable
  checkout can interfere with each other.
- **Main checkout ref namespaces in the shared ref store.** While a linked
  checkout is selected, the main checkout's `refs/bisect`, `refs/worktree`
  and `refs/rewritten` are mounted read-only only if they exist at launch;
  otherwise they live in the writable shared ref store.
- **A registry directory the host deletes.** Host Git deletes the
  `worktrees` directory when the last linked worktree is removed or pruned.
  A main-checkout container that is already running then no longer covers a
  registry the host creates afterwards; the next launch does. Linked
  checkout containers are unaffected, because their view is read-only
  underneath.
- **Sibling checkouts placed inside the selected checkout's directory.**
  Their working files and `.git` pointer are part of the writable
  workspace. Their registrations in the registry stay protected.
- **Nested repositories and submodules** inside the workspace are the
  agent's writable data; only the selected repository's registry and
  linkage are protected.
  Host `status` and worktree `diff` use `--ignore-submodules=dirty` and
  `checkout` uses `--quiet`, so Git starts nothing inside them (see
  [Host Git and nested repositories](#host-git-and-nested-repositories) for
  what it still reads); callers that need a clean tree report what was
  not checked and keep such a worktree. Host `stash` is refused when one is
  present. Host merges run without the work tree (see below), and are refused
  when the Git configuration asks for a signature check.
- **Unqualified combinations.** The guarantee is claimed only for a
  runtime, host platform and filesystem with passing registered
  real-runtime evidence, including the guest's inability to unmount or
  remount the protected mounts. A combination without that evidence is
  blocked or unsupported, not protected.
- **Host Docker access.** See below.

### Host Git and nested repositories

Host Git starts no program inside a nested repository: neither another Git nor
a program that the nested configuration names. `status`, `diff` and `checkout`
still read some files of a nested repository themselves, in the same process:
`HEAD`, refs, and `config` for the repository's format. That tells them which
commit a submodule has checked out. It is reading only, but a Git directory
that Git can't parse can make such a command fail.

Commits of leftover files and workspace snapshots never run host Git in a
nested repository. Git only lists paths and stores objects, from a copy of the
index in a private Git directory. awman reads each file itself, through held
directory descriptors and without following links (`engine::git::file_list`
for commits, `engine::git::snapshot` for snapshots). For line endings and other
in-tree conversion in a commit, Git reads private copies that awman wrote; a
snapshot keeps files byte for byte. Commands that compare or add work tree files (`add`, `status`,
work tree `diff`, `commit`) must not be used there: they start Git inside a
nested repository, with that repository's own configuration. What is left out
is reported.

These commits record a submodule at the commit that is checked out in it.
awman finds that commit itself (`engine::git::nested_head`): it reads `HEAD`,
loose refs and `packed-refs` as plain files, never through a link, with size
limits, and never the nested configuration. The submodule's Git directory must
be a `.git` directory in the work tree, or lie below `modules/` in the outer
checkout's own Git directory. The path in a `.git` file is only compared as
text; the directory is then opened from awman's own path. For every other
layout (a Git directory elsewhere, links, `commondir`, reftable, malformed or
oversized files) the entry of the index stays, and a warning gives the reason.
The commit's object is not looked up, as in Git. A workspace snapshot keeps
the entry of the index, and is refused if the submodule is not exactly at that
commit or has changes. To tell, awman copies the submodule's Git data into a
private directory of its own, without its configuration.

Commits in a live checkout (the user's own, or a session worktree) and staging
after a merge-fix agent follow the same rules (`engine::git::live_commit`).
awman changes a private copy of the index and replaces the live one under
Git's own `index.lock`, only if it is still what was read. On Windows, awman
keeps the lock file open, but not the directories above it, so that Git and
awman can replace other files there meanwhile (`HEAD`, `ORIG_HEAD`,
`MERGE_HEAD`). The open file keeps these directories from being renamed. An
entry whose file
has the size, times and inode that the index records counts as unchanged, as
in Git, and awman does not open it. Entries marked skip-worktree or
assume-unchanged are left as they are, and changes outside a sparse checkout stay out with a warning. Git evaluates the
sparse patterns in a private directory, with an empty work tree and its own
index and object directory; if that fails, every changed path is left out.
A `.gitattributes` file that the sparse checkout leaves out still applies: Git
gets its entry of the index.
Commits of leftover files build the index from a commit instead, so these marks
do not apply to them. `git commit` runs
there, but only with an empty private directory as its work tree
(`GIT_WORK_TREE`) and the private index: it still handles merge state,
messages and identity, and finds no nested repository that it could enter.
Changes that `merge.autoStash` set aside go to the stash list, because Git
would apply them to the empty directory.

Merges (`engine::git::merge`: a worktree's branch, `merge_refs`, and the
fast-forward of a reused worktree) never run `git merge`, which starts other Git
commands in the work tree and follows `branch.<name>.mergeOptions`.

- `git merge-tree --write-tree` computes the result from the two commits, in a
  private directory. That directory gets the `.gitattributes` files of `HEAD`,
  which select how files are merged, and an empty `.gitmodules` file. Without
  the latter, Git takes the committed one and opens a submodule's repository
  below `.git/modules`. Git's exit status decides whether there is a conflict.
  Both names have to resolve to the same commits before and after.
- A submodule that both sides moved to different commits is always a conflict.
  Neither its settings nor its history are read to decide that.
- `git commit-tree` makes the commit before anything in the checkout changes.
- awman refuses a merge that would replace the non-empty directory of a
  submodule by a file, or a file of another repository in the work tree, or a
  directory that is or contains one, ignored or not. `git read-tree` would
  delete them. A repository is a directory with a `.git`, or a bare one: a
  directory with `HEAD`, `objects` and `refs` (the last two can be links),
  unless the outer repository tracks all files in it. awman decides this from its own reads of the work
  tree, which don't follow links. This check and the update of the files are
  separate steps.
- `git read-tree -m -u` then changes the files and a private copy of the
  index, while the live index is locked. A dry run before it finds a local
  change or an untracked file that is not ignored in the way, and then nothing
  changes. Ignored files can be replaced, as with `git merge`. It reads which
  commit a submodule has checked out, and for that the format settings of its
  repository, but starts nothing there and changes no file of one that moves
  to another commit. A submodule's directory with files stays when the
  submodule is removed; if it becomes a directory of files, those are added to
  it.
- The new index replaces the live one, and `git update-ref` moves the branch
  if it is still where it was. `ORIG_HEAD` is written before the files change.
- `read-tree` writes one file after the other, so a failure can leave some of
  them changed, and a full disk stops every further Git command. So awman
  prepares the way back before the files change (`engine::git::merge::undo`),
  and if that fails, nothing changes. `read-tree` first writes the files of the
  merge to a private directory, with the `.gitattributes` files of the work tree
  that the index doesn't have. The index before and after that shows which paths
  change, also those that only the patterns of a sparse checkout add or remove.
  The old files, with ignored ones in the way, are kept in a directory
  `awman-merge-*` in the Git directory: as hard links, or as copies where links
  are not possible. awman creates, reads and removes everything there relative to
  the open directory, never through a link, and creates only new files. This
  needs space for the new files in the temporary directory and in the work tree
  together with the old ones, and for the old ones in a Git directory on another
  file system.
- A hard link changes a time of a file. awman's Git runs no filters and can't
  compare a filtered file with its blob, so awman records the new times itself
  (`engine::git::index_times`), in the private index and, after a failure, in the
  live one while it is locked. It does that only for an entry whose data matched
  the file before the link, and only if nothing but the data that the link or a
  copy changes differs (the changed time; for a file put back as a copy also its
  inode and owner). The data of symbolic links is not recorded.
  A local change is still one, `core.trustCtime` stays as it is, and marks such
  as assume-unchanged stay.
- After a failure, awman compares each path with what was there before and with
  what the merge writes. This needs no Git command, and no disk space where the
  old files are hard links. A file of the merge is moved aside, compared again
  and removed, and then the old files are put back. If the Git directory is on
  another file system, the file is compared again in its place just before it is
  removed, and a change between these two steps is lost. No step follows a link
  in place of a directory. A file with other content stays, and the error names
  it. A file with only the beginning of the merge's content is removed if Git
  reported that it could not write a file, if the disk is full, or if Git was
  killed and there is only one such file. awman can't tell it from a file that
  someone made shorter in that moment. A path that can't be put back doesn't stop
  the others, and the error names it as missing; no unfinished copy stays there.
  Directories get their permissions back, but not another owner or an ACL.
  FIFOs, sockets and devices below a replaced ignored directory have no copy, and
  the error names them.
- A merge deletes `awman-merge-*` when it ends, unless a file could not be
  put back from it; then the error names the directory. If awman itself is killed, the
  directory stays. The next merge in the same checkout deletes it while it holds the lock of the
  index, without following a link, if it still has the mark (`reserve`) and no
  process has that locked. One with the only copy of an ignored file stays, and
  awman warns about it.
- If a step after the replacement of the live index fails, such as moving the
  branch, awman does the same and puts the old index back. If something was
  staged meanwhile, `git read-tree` takes only the merge out of the index. If
  the index can't be changed, the files stay too, and the error says so. Another
  program that commits to the branch during a merge or its resolution stops the
  merge; its commit is not undone.
- A conflict is left as `git merge` leaves it (marker files, unmerged entries,
  `MERGE_HEAD` or `SQUASH_MSG`, `MERGE_MSG`), so that the merge-fix agent and
  the user can go on with ordinary Git commands. The index is built in a
  private copy while the live one is locked, and replaces it last, so that
  files with conflict markers are never staged as resolved. After a failure,
  the lock stays until the files are taken back. Files in the Git directory
  are replaced by renaming, never written through a link. In a sparse
  checkout, a file in place of a conflict outside its area stops the merge
  first, unless it equals the entry of the index.
- After the merge-fix agent, awman warns about an unmerged path that never had
  conflict markers and is staged as the merge target had it, or that the merge
  target had deleted and is staged as the other side had it. After a squash,
  the first case also keeps the worktree and its branch.
- The merge target is checked for changes again before a merge is retried after
  the merge-fix agent ran.
- No merge path falls back to `git merge`. An older Git than 2.38 is refused for
  merges only; a fast-forward of a reused worktree does not need it.

### The `docker()` host-control grant

`docker()` gives the agent the host Docker daemon. It is the one accepted
exception to this section: an agent holding it can ask the daemon for new
host mounts and thereby modify files outside its workspace, including other
worktrees' Git metadata.

- **Typed and closed.** `docker()` takes no arguments; a socket path or any
  other argument is a parse error. It never becomes a directory overlay,
  and a `dir()` overlay naming a Docker socket or control path stays
  refused. The Docker backend's bridge (socket or named pipe, host
  `docker` group) is unchanged; builtin and Apple Containers
  have no bridge and refuse the grant.
- **Explicit grant only.** The grant takes effect only when it is declared
  by the caller or the trusted user: `--overlay 'docker()'` on the
  invocation (CLI/TUI, or an API request where the retired flag was
  accepted), `--set overlays=…`, `AWMAN_OVERLAYS`, or the user's global
  configuration. A declaration in repository configuration, named-project
  configuration, a workflow file (top level, step, setup or teardown), a
  generated workflow or a squad task is a request, never a grant: without
  an explicit grant it is ignored with a warning that names its source and
  how to grant it. Worker leases and queued named-project jobs keep
  refusing host Docker access. Provenance is retained through collection;
  the effective grant is decided once and carried to launch options.
- **Refusals on the effective grant.** A read-only workspace (flag, plan
  mode, read-only step or engine) with an effective grant is refused before
  any agent starts, whatever route declared it. A runtime without the
  bridge refuses likewise. These checks read the collected effective grant,
  not the spelling of a flag.
- **Warning.** Before every agent execution with an effective grant (first
  launch, workflow steps and remediation agents, leaders, audits and
  authoring sessions, reuse of a running container, interactive and
  noninteractive, CLI, TUI and API) awman emits once for that execution,
  through the user-message sink (stderr on the CLI, never structured
  stdout): `docker() gives the agent access to the host Docker daemon. It
  can start containers with additional host mounts and modify files outside
  this workspace, including other worktrees' Git metadata. Worktree mount
  protection does not cover this access.` Repeated declarations produce one
  warning; a grant from configuration is not quieter than one from a flag.
- **Protection stays in place.** The protected Git mounts are built the
  same with or without the grant, and no other overlay gains anything from
  it.
- **Retired flag.** `--allow-docker` is removed. It is answered before
  parsing with a migration hint to `--overlay 'docker()'`; there is no
  second code path.

Implicit or unauthorized enablement, loss of provenance, a missing warning,
a read-only or runtime refusal that can be bypassed, or a generic overlay
obtaining the socket are security defects, not part of the accepted
exception.

## Cleanup safety

`awman clean` deletes user data and runtime objects, so every rule here is a
security rule. The command contract is in `aspec/uxui/cli.md` ("Cleanup
(`clean`)") and the plan model in `design.md` ("Cleanup plan and
inventories"). A violation of any rule below is a defect, not a trade-off.

### What may be a candidate

- Only awman-owned state under the resolved data home and the configured
  builtin `stateDir` (resolved through `DataPaths` and configuration, which may
  place it outside the default `~/.awman`), and only awman-owned objects in a
  supported runtime family: Docker, Apple Containers and builtin. Docker
  Sandboxes (`sbx`) was removed as a runtime; clean has no SBX inventory and
  never lists, inspects or removes anything in one.
- Ownership is proved by trusted ownership metadata (awman's labels, its own
  store records) together with the established naming convention and a
  type/identity check. A name or path match alone never authorizes a
  destructive operation, and a label is not trusted without the matching
  identity.
- Global skills, settings profiles, credentials, API keys and auth state,
  configuration, project definitions, the live database, release-private
  staging and evidence, and any file clean does not recognize are never
  candidates because of where they live.
- Runtimes are inspected through the already configured local endpoint or
  state root only. Clean never starts a daemon or service, never changes the
  selected runtime, never enumerates other Docker contexts or remote hosts, and
  never scans a parent directory. A missing or unreachable runtime is reported
  as skipped.

### Uncertainty retains

- Absence of a reference is established only by a complete, readable,
  authoritative source. A missing or corrupt index, an unreadable store, an
  inaccessible owning repository, an incompatible builtin session protocol, a
  lost runtime connection, a probe that timed out or was cancelled, and a
  reference source that was not collected all yield *unknown*, and unknown
  protects every candidate that source could have referenced. It is reported
  as retained with the reason; it is never treated as "unused".
- Age is never proof. Neither is a missing mirror file, a broken `.git`
  pointer, or the fact that an object's owner cannot be found.
- A failure in one category or store retains that category's affected
  candidates and does not stop independent categories.

### Live references

A candidate is eligible only when nothing in the reference-root inventory
refers to it: registered projects and their setup, base and agent image
identities; active and resumable workflow runs, including failed runs that
can resume; registered worktrees, worktree adoption and cleanup records and
squad tasks; worker leases and installed lease images; live and stopped
sessions and sandboxes, pending profile cleanup and native ownership records;
image import, build and acquisition leases and pending receipts; and API
session, terminal and execution lifecycle state. Images are matched by stable
identity and digest as well as by tag, so a renamed or retargeted tag does not
remove liveness. A layer is unreferenced only when no retained registration
and no live or pending sandbox or import refers to it.

### Enabled-builder source images are retained

With `runtime.builtin.builder.enabled` and a `docker-local` or `apple-local`
source, `source_freshness` consults the builder's store before every launch
even when the builtin copy is installed, and a missing source image causes a
rebuild. Clean therefore keeps, in both the builtin registry and the source
store, the project/base and agent image identities (and the dependencies the
next normal launch needs) of every live project, resumable workflow, existing
worktree and squad task, and of every active or pending preparation and
lease. They are reported as `retained: enabled builder source for <owner>`
with size and store. `source_freshness` semantics are not changed to make
these images disposable; treating a missing source as "no newer source" would
need its own design and evidence. Other proven-unused builder images remain
candidates.

### Deletion

- **No unscoped prune.** Clean never invokes a system, image, builder or
  volume prune, nor any other operation that selects its own victims. Every
  removal names one reviewed object by stable identity. Where a backend offers
  only an unscoped prune for a category, or cannot prove ownership and non-use
  of individual entries (builder cache, volumes), that category is reported
  as unsupported and retained.
- **The preview is a proposal.** It grants no permission over whatever later
  exists at the same name or path. After confirmation or `--yes`, each
  candidate is revalidated — identity, ownership and live references —
  immediately before it is removed.
- **Under the producer's exclusion.** Revalidation and removal happen while
  holding the same per-store or per-resource lock or lease that the producers
  of that resource take (image import, build and acquisition; catalogue and
  layer-store mutation; session, workflow and worktree creation). Rechecking
  without that exclusion is not sufficient. No store or runtime lock is held
  while waiting for the user, and a lock that cannot be obtained within its
  bound retains the candidate.
- **Only the reviewed identity.** A candidate that changed or became active
  is retained with the reason. One that is already gone is "already absent"
  and earns no deletion credit. A replacement at the same name, tag or path
  is never removed in its place.
- **Confined, no-follow filesystem removal.** Paths are removed through the
  existing confined no-follow helpers, relative to an owned root whose own
  identity is rechecked at the mutation boundary. A symlink, reparse point or
  substituted directory at the candidate or on the way to it is refused;
  nothing is followed out of the owned root, and nothing outside it is
  unlinked or truncated.
  Platforms without identity-bound filesystem removal retain these entries as
  unsupported at preview and mutation; a path-based recursive delete is never
  a fallback. The current confined removal implementation supports Unix only.
- **Order.** Stopped containers, sandboxes and sessions are removed before
  images; images and image registrations before the layers they leave
  unreferenced; associated files only once their owner's lifecycle allows it.
  Layer reachability is recomputed after registrations are removed, under the
  layer store's mutation lock; a shared layer is never removed because one of
  its images was.
- **Idempotent and interruptible.** Catalogue updates are atomic under the
  catalogue's own lock. An interruption leaves a consistent catalogue and the
  ownership evidence needed for a later run; running clean again converges.
  Two concurrent clean runs never both take credit for one object.
- **Dry run** performs no mutation of any kind.

### Keychain

The saved squad daemon environment is removed only with the explicit
`--squad-env` flag, through the same preview and confirmation. Its values are
never printed or logged.

### Worktree teardown

Workflow and session teardown reports the registration and the directory of
an owned worktree as separate outcomes and removes the directory as part of a
successful eligible cleanup. A directory that could not be removed is
reported as incomplete teardown with enough identity retained for later
reconciliation. Historical orphan directories are reclaimed only by clean,
only under the configured worktree root, and only with no Git registration,
no live or resumable owner and demonstrably no uncommitted, untracked or
unpublished work as far as local remote-tracking information shows; no
network fetch is made and missing publication evidence retains the
directory. The dirty, unpushed, pre-existing and resumable protections of
"Prelaunch worktree cleanup" are unchanged.

## Remote session push-back

When a remote API session is created with `push: true`, awman pushes the session branch to `origin` after a successful `exec` command. This is a host-side Git operation; all agent work still happens in containers. The clone lives under `<API root>/sessions/<id>/<repository-folder>`. The API root is selected in order from `AWMAN_API_ROOT`, `AWMAN_CONFIG_HOME/api`, `XDG_DATA_HOME/awman/api`, or `~/.awman/api`.

- **Credentials:** every host-side transport operation in a session (clone, setup fetch, merge-ref `ls-remote`, push-back `ls-remote` and push) disables system Git configuration and uses the session's credential choice. Without `git_auth`, the daemon user's global Git configuration and credentials (including SSH keys and user/global credential helpers) are used. With `git_auth`, inherited helpers and global authentication files are excluded, and the supplied credential is used. Prompting is disabled (`GIT_TERMINAL_PROMPT=0`; default SSH uses `BatchMode=yes`).
- **No force:** awman never force-pushes. A rejected push fails the command with a `push` stage error and leaves local commits in the clone.
- **Untrusted metadata:** agents can write the clone's `.git`, so absence of hooks immediately after clone provides no protection. Push-back imports only inert objects and refs into a private Git directory outside the mount, rejects symlinks/special files in imported metadata, disables hooks and fsmonitor explicitly, and never imports the clone's config, index, alternates, attributes, or signing/transport helpers. Work-tree staging/committing uses no system/global config, preventing configured filters from executing on agent files. Only identity values and the inert object format are preserved; transport uses a newly authored `origin` pinned to the session's persisted `repo_url`, with trusted host credentials. No agent-authored configuration is evaluated as host commands. Commit objects and the resulting index/ref are copied back without executing Git in the writable clone.
- **Scope:** only `refs/heads/<session branch>` on `origin` is pushed, and only when the session was explicitly created with `push: true`. Explicit workflow `push_branch` steps execute in the container, accept branch names rather than force options/refspecs, and delimit positional arguments with `--`.

### Workspace snapshots

A snapshot is taken on the host, from a clone that an agent may be changing at
that moment, and is then pushed where others can read it. So these rules hold:

- **No program from the clone runs.** Git works in a private directory outside
  the mount, with none of the clone's configuration, hooks, filters or
  attributes. The same holds for every submodule.
- **No file from outside the clone gets into a snapshot.** Git only lists paths.
  awman opens each one itself, relative to the clone and without following a
  link in any component, so a directory that is swapped for a link leads
  nowhere. Git's alternates are never copied.
- **No name from outside the clone gets into an error.** Git lists by path and
  can follow such a link. awman confirms with the same reader that a path is the
  clone's before it names it, and never passes on what Git prints while listing.
- **Copying is bounded.** A private directory holds at most 10 GiB of the
  clone's Git objects, also counting those linked from the one before it. All submodules together may cost 100 repositories, 1 GiB and
  200,000 entries. A file is copied up to the size it had when it was opened,
  and cancelling stops a copy.
- **An unchanged file is skipped only where its times are reliable**: on ext4,
  XFS and Btrfs under Linux. Everywhere else every file is read again.
- **Clean-up removes only what the caller no longer needs**: never a snapshot of
  a later owner, the one just taken, or one still on its way.

Snapshots are for the local owner only. Anyone who can read the repository can
read the ones stored there.

### Session leases

A lease says which external owner may use a session. It protects one owner's
workspace from the work of another, not one user from another.

- **Leases are for the local owner only.** The lease routes are owner-only. The
  fields on shared routes (`lease`, `lease_epoch`, `?epoch=`) are refused in
  Layer 2 with `403 forbidden` for any other caller, also when the epoch is right.
- **A network key can only read a leased session.** It can't send, cancel or
  close anything in it, and gets `lease_required`, never a hint at the epoch
  that would work. Reading shows the lease: neither `owner` nor `epoch` is a
  secret, and neither grants anything by itself. As before, a key can type into
  a terminal only where the command's sender set `allow_remote_input`.
- **The end of a lease is recorded before its containers are stopped**, in one
  transaction that also blocks the session until the runtime has confirmed them
  gone. An expired lease counts as held until a higher epoch takes it over, so
  an unowned request can't slip in between.

### Services on the host (`host.awman.internal`)

`network.hostPorts` names the TCP ports of the host that an agent may use. A
repository file may only narrow the global list. What it means depends on the
runtime, and wherever awman shows the key it must say so:

- **Builtin enforces it.** The host-side network stack connects a listed port to
  the host's loopback and refuses every other host port. The guest's traffic has
  no other way out.
- **Docker does not.** The list only decides whether containers get the name
  (`--add-host host.awman.internal:host-gateway`). awman applies no egress policy:
  a container reaches whatever listens on an address that its network can reach,
  listed or not.
- **Apple Containers does not either**, and has no option that gives a container
  the name. awman does not change the host's DNS for it.

`host_access` in `GET /v1/status` gives the address on which a service must
listen, never `0.0.0.0`. It describes the host's network, so only the local owner
gets it; a request with an API key gets neither the field nor the capability. It
is left out when awman cannot tell the address. The bridge address is open to
every container on that bridge and loopback to every local process, so a service
there must authenticate its callers.

### Host Git configuration and session credentials

Every host-side Git network operation disables the system Git configuration. A
push session without `git_auth` may use the daemon user's global Git
configuration, credential helpers, SSH agent and SSH configuration. It cannot
use system-wide Git settings. Repository-scoped transport settings are not
trusted for host transport.

#### Programs named by repository configuration

Host Git commands are built not to use programs that a repository's
configuration names, within the scope given below.
`src/engine/git/host_command.rs` is the only constructor.

- **Fixed settings** turn off the hooks directory, fsmonitor, signing, automatic
  maintenance, external diff, submodule recursion and the `ext` protocol. Hook
  events are turned off by name as well (`hook.<event>.enabled`), because Git
  2.54 and later also run hooks that a configuration file defines.
- **Named drivers** (`filter`, `diff`, `merge`, `hook.<name>`) are read by one
  query first and overridden for the command, from every scope, the user's
  global configuration included. The query follows every `includeIf` in the
  repository's configuration whether or not its condition holds, and every
  `config.worktree`, because `worktree add` and `worktree remove` also read what
  applies only in a linked worktree. Names are passed as exact bytes. A
  conditional include that is not a regular file, and more than 64 of them, are
  refused.
- **Transport programs** in the repository's scope are also overridden for
  local commands. awman asks Git not to fetch missing objects of a partial
  clone (`GIT_NO_LAZY_FETCH`, Git 2.45), and overrides the repository's
  transport programs for all versions. In a partial clone, or if the repository
  names an upload or receive program, local commands also refuse transport from
  a path on this machine (`protocol.file.allow=never`). Commands that contact a
  remote on purpose may use one in a partial clone.
- **Commands that read or write content** use a private configuration file that
  awman writes (`ConfigView`) on Unix: queries through `PrivateIndex`, the
  commands of a merge that look at files or merge them, `stash`, the files of a
  new worktree, and `worktree remove` without `--force`. The view holds only an
  allowlist of settings that describe the repository, and the names of its merge
  drivers with awman's own value, so a change of the repository's configuration
  during the command has no effect. Objects, refs, HEAD and attributes stay the
  live ones. What such a command writes to the configuration is lost, so awman
  adds a worktree without its files first, and then writes those.
- **One view for each operation.** The queries of one operation (a refresh of
  the TUI's summary, a command result, a commit in a live checkout) share a view
  and the overrides for the user's global drivers. That is safe because nobody
  else writes the view. A global `includeIf "onbranch:…"` is followed whether or
  not it holds, as the branch can change in between. awman assumes that the
  user's global configuration does not change during an operation. No such result
  is kept for commands that read the live configuration: each has its own query.
- **Time limits.** Each of these queries ends after at most 60 seconds: Git
  waits without end if an ignore file is a FIFO. awman copies an index only if
  it is a regular file. In a commit of a live checkout and in a merge, each
  command may take ten minutes, because the checkout can be large. This
  includes the `status` that awman runs before it creates or merges a
  worktree.
- **Scope.** `checkout` and `reset` in clones that awman makes, `rerere`,
  commands that only change refs, the index or the list of worktrees, `commit`
  (with an empty work tree), and all commands on Windows, where making a view
  needs a privilege, read the live configuration right after the query that
  lists its drivers. The overrides fit the configuration as it was at that query.
- **Minimum version.** The overrides need Git 2.31. An older host Git ignores
  them, so awman checks in the same query that they took effect and refuses to
  continue otherwise.

When a session supplies `git_auth`, awman uses that credential consistently for
clone, fetch, remote-ref lookup and push. It clears inherited Git credential
helpers, does not consult global credential configuration, and uses a private
Git home so global authentication files such as `netrc` are not fallback
sources. The credential is held in daemon memory and served to Git through a
short-lived owner-only Unix socket or Windows named pipe; it is not written to
the session database or placed in process arguments or environment variables.
Only phase containers that need Git access receive the credential, through
private stdin into a container-local, memory-only Git credential cache. Its
socket is scoped to the session's protocol, host and repository path; removing
the phase container destroys the cache. A phase receiving it is trusted
with the reusable credential and can copy it; repository matching is not a
confinement boundary for a malicious recipient. Use repository-scoped,
short-lived credentials.

Repository URLs containing user information, query strings or fragments are
rejected. Supply credentials through `git_auth` or the daemon user's Git setup.
If the daemon restarts after a credentialed session is created, the secret is
gone. The session fails closed with `credentials_lost`; create a new session
with credentials rather than retrying the old one. Authentication refusal is
reported as `git_auth_failed`.

## Workflow prerequisite credentials

`HostSecretCommand` is a narrowly scoped host-execution exception for obtaining a workflow GitHub token. It accepts an argv vector and never invokes a shell; resolves and canonicalizes the executable before execution; refuses known first-party agent binaries, custom-agent binaries supplied by the command layer, and wrappers that would launder those binaries; clears the inherited environment to an explicit allowlist; uses a private temporary working directory; defaults stdin to null; and enforces a bounded timeout and process-group termination. Token output is validated and returned only as a secret value. When user approval is required, review shows the exact argv, resolved executable path, and timeout. Repository-scope commands require approval keyed to the canonical repository root and a hash of the exact argv; changing argv requires new approval. No credential-acquisition path may execute an agent binary on the host.

Workflow grants are ephemeral command state, never session or workflow-state data. Each grant is limited to the repository/run, the relevant remote and credential kind, and only the setup or teardown steps whose declared needs require it. A selected SSH key is mounted read-only to only the relevant phase-step container; token environment values are injected only into the relevant step, and token-authenticated CI receives the token through an explicit typed engine input. Before non-cancelled teardown, granted credentials are rechecked; only an existing host-command token grant configured for `beforeTeardown` may be refreshed. Cancellation cleanup receives no grants and skips publishing steps. Dynamic workflows narrow grants to the generated workflow's actual needs and discard unused grants.

An identity selected in a task prerequisite interview retains a typed
commit-step-only scope when saved on the task. It does not become a run-wide
fixed identity. Explicit fixed-identity configuration/flags retain their
existing run-wide scope. Older serialized policies without the scope field
retain that existing scope.

Remembered decisions are stored in `~/.awman/prerequisite-grants.json`, scoped by canonical repository root, normalized remote, and credential kind. The store contains decisions and key selection metadata only, never private key bytes or token values. Revocation is supported. Repository configuration can never grant host credential use: it may narrow policy, suggest a key, or define an acquisition command that needs its own exact-argv approval. Credential `allow` policy is limited to trusted global/task/explicit-flag sources; repository `allow` is ignored. Repository policy also cannot turn preflight off, relax global unresolved `fail`, expand the configured token environment-variable set, or disable globally enabled token verification. API clients cannot widen credential grants unless the global-only `workflows.prerequisites.allowApiClientGrants` setting enables that behavior.

Workflow prerequisite grants exclude `run_shell`, `run_script`, main agent steps,
`on_failure` remediation agents and dynamic/squad leaders. A single SSH key is
mounted read-only as `~/.ssh/awman_push_key`, with `IdentitiesOnly=yes` and a
writable private copy of `known_hosts`. Credentialed Git transport uses private,
controlled metadata, a pinned approved URL, no checkout hooks or URL rewrites,
and no checkout-selected helpers or SSH commands. HTTPS helpers answer only for
the approved host and path. New generated destinations require a fresh decision.

A grant's own non-secret settings (`GIT_CONFIG_NOSYSTEM`, `GIT_CONFIG_GLOBAL`,
`GIT_CONFIG_SYSTEM`, the `GIT_CONFIG_COUNT`/`KEY_n`/`VALUE_n` session helper,
`GIT_DIR`, `GIT_WORK_TREE`, `GIT_TERMINAL_PROMPT`, `GH_PROMPT_DISABLED`,
`GH_REPO`, `GH_HOST`) are awman-authored and reach the step container as
`KEY=VALUE` literals. They are never passed by name: a name-passed value is set
in the host runtime CLI's own environment, and the caller-env deny-list
(`GIT_CONFIG_*`, `SSH_*` and the other client-configuring names) stays in force
for every `env()` value and secret. A grant literal wins over an `env()` value,
command secret or workflow-file step `env` entry of the same name, so a
workflow cannot replace the settings that isolate the step's transport. Only
tokens (`AWMAN_GIT_TOKEN`, `GH_TOKEN`) and the run's fixed identity are
name-passed, keeping them out of argv and registered for output redaction.

The final mount validator recognizes private publication metadata only through
an ownership token issued by its `RemotePushGit` helper. The token retains the
helper, pins the directory's source identity, and admits exactly one bind at
the helper's original host path and its fixed guest path outside `/tmp`.
Generic overlays cannot acquire
this authority; aliases, conflicting mounts and checkout Git metadata remain
subject to the protected-view rules.

Host token tools are trusted installed programs outside Git checkouts. Known
agent identities (including canonical paths and content hashes of configured
agents), shells, interpreters and launch wrappers are refused. Review binds argv,
canonical executable and executable content; execution uses a verified private
snapshot. Changing installed content requires a new approval. This boundary
cannot infer arbitrary program semantics: approving an installed token tool also
trusts its interpreter, libraries and transitive behavior. Do not authorize a tool
that delegates to an agent. Output is bounded while running, errors withhold
untrusted diagnostics, and the process group is cleaned up on every exit. Tokens
stay in secret-typed launch overrides until the runtime child environment is
constructed; runs holding token grants use filtered phase streams, including
CLI/TUI, so raw terminal or attach output cannot precede redaction.

### WI 0144 test and release execution boundaries

No self-hosted runner executes repository workflows. All workflow jobs,
including every release asset build and verification, run on GitHub-hosted
runners, and `release.yml` uses no environment, release secret or local action.
Only its `produce` job can write attestations and OIDC tokens; its `validate`
job only reads. The Git tag and the GitHub release are created solely by the
maintainer's authenticated `gh` login from `make release`, which creates the tag
at the commit every attestation names as its source.

Default agent images are pushed and tagged by workflow jobs with their own
short-lived `GITHUB_TOKEN`; no registry password or other secret exists.
`packages: write` is held by exactly three jobs: publish and cleanup of
`images.yml`, and the tagging job of `images-tag.yml`. The workflow lint enforces
that list and allows no trigger but a schedule or a manual dispatch, no use of
`secrets`, no expression inside a script, no called workflow, job container or
service, and no checkout that keeps credentials. `issues: write` is held only by
the report job of `images.yml`, which runs nothing from the repository or an
image. The tagging job also has `attestations: read`.

Jobs that run image content or vendor installers hold no write permission. The
hashes of the accepted archives reach the publishing job as job outputs, not as
an artifact that another job could replace. That job unpacks exactly those
archives and checks their configuration and layers again itself, without running
a program from the image, before it logs in to the registry. A version tag is
written only for a digest in a seal that matches the release's annotated Git tag,
and only after every image in that seal has a valid attestation of `images.yml`
for the release commit. There is one other accepted source, for an image that a
release went out without: the file `late-image-<name>.json` on the release-state branch.
That seal must list the name as left out, the file must name the same version,
commit and repository, and the digest needs the same attestation. The release
command writes the file once, and a tag is never moved to a second digest.

Accepted residual risks: the late-image file is not covered by the seal, so a
person with write access to the state branch could choose which attested build of
the release commit an image that was left out gets. Package write access can move a tag outside these
workflows, which the nightly detects (a differing or unknown version tag and
missing evidence all fail) but does not prevent. An unedited `images.yml` refuses
a nightly off the default branch, but a person who may push a branch and dispatch
workflows can edit that check away there. Attestations name the branch and commit,
so a user who verifies them, and the release, reject such an image.

Branch protection, approval rules and tag rulesets are optional repository settings; preflight reports the ones
this login cannot satisfy but they are not admission requirements.

Native guest, Apple Containers and Docker checks run on the operator's Apple
Silicon Mac and on a Linux host reached over SSH, from prebuilt kits whose
archives are attested and whose files are bound by a digest manifest. The kit is extracted only after
verification, into a fresh owned root, rejecting absolute or traversing paths,
links, devices, duplicates and oversized expansion; only allowlisted kit files
keep executable bits. Nothing is compiled, signed or rebuilt on a native host,
no GitHub token or other credential is sent to it, no checkout is required on
it, and any host work is tied to an owner lease so that only identified owned
descendants are ever terminated. Hosts allocate private short roots (mode 0700,
no-follow). Synthetic task agents run only inside the guest or container started
by the exact asset; every host mount lies within the check's private state, no
parent of the private test repository is mounted, and the controller checkout is
never mounted. Apple Containers and Docker objects are removed only by names,
tags and an owner label reserved for that run, never by pruning, and a leaked or
unverifiable object voids the result.

The `HostAgentPinger` exception above is unchanged: the release command adds no
trigger and no second host-agent mechanism. Native results are operator
evidence, not Actions attestations; the build provenance of every asset is
an Actions attestation, and publication requires both. Native kill and
containment behavior on macOS and Windows must be validated on the real
platforms; a Linux-only fake does not certify it.

The release gate and the build evidence are verified by the operator's tool from
the authenticated service record, never from an uploader's summary: run,
attempt, job and artifact identities, the exact compiled test inventory and
passing JUnit must reconcile, and a skipped, missing, duplicated or short
result cannot satisfy a required cell. The release plan's publication policy
digest is re-checked before sealing and again before landing, tagging and
publishing; a change to publication-critical policy blocks rather than being
trusted. Evidence expires after at most 14 days. The accepted residual risks of
the narrower release gate are in `aspec/devops/release.md`.

The test supervisor rejects registered host keychain/clipboard/agent names before
checking ordinary executable allowlists, and still examines registered
interpreter arguments. Only explicit FakeCli installations receive the separate
fake provenance exception. This is a test discipline guard, not a transitive
execution sandbox: a permitted native executable can start other executables.
Linux session creation is constrained and escaped children retaining private
root environment values are detected, killed with PID creation-time checks and
reported as leaks. A hostile program that erases ownership data requires a
kernel containment boundary. macOS and Windows containment/kill recovery must be
validated on native runners before release cutover.
