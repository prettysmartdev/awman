# Work Item: Feature

> Superseded in part by [WI 0236](0236-aw-manifest-handoff-kept-forks-and-fewer-refusals.md):
> delivery through an aw approval record (D1), hook-state qualification (D2) and the
> explicit-`--yolo` rule described below are no longer current.

Title: Fully support aw (agent-wasm) as a built-in agent
Issue: https://github.com/prettysmartdev/awman/issues/179

## Summary

Add [aw](https://github.com/prettysmartdev/aw) as a built-in named `aw`, available wherever awman's built-ins are selectable. Users configure aw on the host, then use `awman chat --agent aw`, seeded TUI sessions, one-shot prompts and workflows inside awman's existing containers or microVMs. Native chat remains the default: never switch it to `-s`/`--stdio`.

**Reviewed on 2026-12-25 against aw main [`865cf6d931f9`](https://github.com/prettysmartdev/aw/commit/865cf6d931f9a43afaf596b4e7cff790016e0c81980512c5772d9329229ddce4) and awman main [`18d01bc5bef8`](https://github.com/prettysmartdev/awman/commit/18d01bc5bef85c4067649d1491b66face0630c3d).** This is source review and an implementation plan, not build or runtime evidence. The prior review at aw `49e6be8` / awman `832d776` is superseded.

**Release dependency:** the required v0.3 features are implemented on aw main, but v0.3.0 is not published. The latest published release is v0.2.0, and main's workspace package version still says `0.2.0`. Do not infer feature availability from that development version string. Complete the integration, test implementation and documentation now on a feature branch and open a **draft PR**. A separate follow-on agent takes over that same PR after aw v0.3.0 is publicly released to verify the release contract, finish pins and run final checks. Publication blocks final qualification and merge, not the bulk of implementation. Recheck main and the release tag before merging.

aw remains a separate project; #151 is closed. Docker Sandboxes and its second option model were removed in #157. Use the current single container option model and the existing Docker, Apple Containers and builtin routes.

### Changes from the previous issue

- The upstream feature dependencies below are **closed and implemented**, not pending proposals.
- Remove the proposed minimum-version admission rule and `CliMajorRequirement` extension. awman's current spec leaves agent versions to user Dockerfiles; only the OpenCode 1.x/2.x distinction has version admission. `aw.cli_version` is `None`.
- Exact-ID resume follows the session's recorded manifest. It must not automatically select the current directory's `aw.toml` or current default and pass it as `-m`.
- awman's retained profiles may not carry executable configuration or permissive approvals. Copying all of `sessions/` unchanged, including aw's saved “always” answers, violates that contract.
- `--fork` is copy-on-first-accepted-edit, not immediate isolation. Fork manifests live in the private config copy and are not retained by a history-only profile.
- `aw init` adds file tools and `aw-context-system` only when the user accepts file access; it optionally adds `aw-tools-manifest`. It adds neither shell tools nor skills.
- Cover the complete default/starter component set in the image cache, including `tools-manifest`; distinguish pinning with `aw update` from warming a committed lock with `aw check`.
- Add explicit plans for host-ping environment isolation, manifest path/provenance resolution, trust revalidation, safe profile metadata, and fresh host settings alongside profile history.

### Delivery in two agent passes

**This issue is ready for implementation before aw v0.3.0 is public.** Agent A owns the complete implementation and a reviewable draft PR; Agent B owns published-release qualification on that same branch. The original acceptance criteria remain the final merge criteria. Nothing in this split permits shipping an unqualified built-in or weakening the existing security/testing contract.

| Work | Agent A — now, draft PR | Agent B — after public v0.3.0 |
|---|---|---|
| Specs, shared definition, argv, catalogue and capability declarations | Complete P0/P1 and update specs before code | Reconcile only actual release/awman-main drift |
| Trust, reviewed-byte delivery and host-ping isolation | Complete P2, including design proofs and regression tests | Revalidate against released behavior; fix discrepancies |
| Settings, mounts, image/cache preparation | Complete P3 code, Dockerfile, preparation manifests/lock structure and validation tooling | Fill verified release archive checksums and component digests; build both architectures |
| Lifecycle and automation | Complete P4 with production-path fixture replay | Confirm OSC, blocking and cancellation with released aw |
| Profiles and exact resume | Complete P5 sanitizer, selection and resume using reviewed-source fixtures; prove safety/failure paths | Requalify actual released hook/session layouts and fresh-container resume |
| Tests and infrastructure | Author/register all required tests and fixtures, run hermetic gates, and execute available permitted runtime checks | Execute published-binary and remaining platform suites; rerun final gates |
| User docs and handoff | Complete docs, capability tables, migration guidance and exact continuation instructions | Adjust for observed release differences and link final evidence |

Do not leave the trust-binding design, ping policy, sanitizer, boundary/guest test implementation or user docs as “finish after release.” Those are Agent A work. Any unresolved engineering issue must be listed separately from the upstream publication blocker; a partially implemented branch may have an early draft PR, but does not meet the draft handoff acceptance below.

## User stories

1. As an aw user, I can use my existing manifest and explicitly supplied credentials inside awman's isolation, without a custom agent definition or an awman-authored replacement agent.
2. As a project user, I can give aw a task, project instructions, delivered skills and authorized additional directories, with clear failures when my manifest lacks a required capability.
3. As a workflow operator, I can distinguish completion, approval blocking, failure and cancellation without scraping the terminal or claiming full automation support.
4. As a local profile owner, I can resume an exact recorded session in a fresh container without importing executable configuration, credentials or remembered permissive approvals from guest state.

## Upstream baseline and remaining dependencies

| Contract | Current main | Upstream tracking |
|---|---|---|
| Seed native chat | `--message TEXT`; its next argument and `-p`'s next argument accept leading `-` | [aw#122](https://github.com/prettysmartdev/aw/issues/122), closed |
| Resume | `--resume ID`; exact ID selects the recorded manifest unless a compatible explicit manifest is given | [aw#122](https://github.com/prettysmartdev/aw/issues/122), closed |
| Terminal state | Root OSC 7501 records, normally on stderr in terminal chat | [aw#123](https://github.com/prettysmartdev/aw/issues/123), closed |
| Prepare without model credentials | `aw check`, `aw update`, `aw trust` accept unset secret references; execution still requires needed secrets | [aw#124](https://github.com/prettysmartdev/aw/issues/124), closed |
| Permission mode / appended instructions | Component-owned `--approval ask\|allowlist\|allow-all` and `--append-system TEXT` | [aw#125](https://github.com/prettysmartdev/aw/issues/125), closed |
| Project instructions | `aw:context-system`, included by init with file access | [aw#42](https://github.com/prettysmartdev/aw/issues/42), closed |
| More directories | Repeatable `--add-dir DIR`, only for hooks opting into `{add-dir}` | [aw#128](https://github.com/prettysmartdev/aw/issues/128), closed |
| Manifest forks | `--fork` / `AW_FORK=true`, created on the first accepted write | [aw#91](https://github.com/prettysmartdev/aw/issues/91), closed |
| ACP, including cancellation | Not part of this integration | [aw#72](https://github.com/prettysmartdev/aw/issues/72), open, v0.4.0 |
| Local manifest inheritance | Not part of this integration | [aw#127](https://github.com/prettysmartdev/aw/issues/127), open, v0.4.0 |
| Correlated event stream | Not part of this integration | [aw#126](https://github.com/prettysmartdev/aw/issues/126), open, v0.5.0 |

Implementation references, pinned to the reviewed aw commit:

- [Command and location contracts](https://github.com/prettysmartdev/aw/blob/865cf6d931f9a43afaf596b4e7cff790016e0c81980512c5772d9329229ddce4/docs/07-command-reference.md), [chat, resume, fork and approval behavior](https://github.com/prettysmartdev/aw/blob/865cf6d931f9a43afaf596b4e7cff790016e0c81980512c5772d9329229ddce4/docs/02-chatting.md).
- [Manifest locator](https://github.com/prettysmartdev/aw/blob/865cf6d931f9a43afaf596b4e7cff790016e0c81980512c5772d9329229ddce4/crates/aw-data/src/locate.rs), [resume selection](https://github.com/prettysmartdev/aw/blob/865cf6d931f9a43afaf596b4e7cff790016e0c81980512c5772d9329229ddce4/crates/aw-command/src/resume.rs), [session record schema](https://github.com/prettysmartdev/aw/blob/865cf6d931f9a43afaf596b4e7cff790016e0c81980512c5772d9329229ddce4/crates/aw-data/src/session/record.rs).
- [Default and starter component catalogue](https://github.com/prettysmartdev/aw/blob/865cf6d931f9a43afaf596b4e7cff790016e0c81980512c5772d9329229ddce4/crates/aw-data/src/defaults.rs), [init choices](https://github.com/prettysmartdev/aw/blob/865cf6d931f9a43afaf596b4e7cff790016e0c81980512c5772d9329229ddce4/crates/aw-command/src/init.rs), [image preparation and plugin locks](https://github.com/prettysmartdev/aw/blob/865cf6d931f9a43afaf596b4e7cff790016e0c81980512c5772d9329229ddce4/docs/03-manifests.md).
- [Trust](https://github.com/prettysmartdev/aw/blob/865cf6d931f9a43afaf596b4e7cff790016e0c81980512c5772d9329229ddce4/crates/aw-command/src/trust.rs), [referenced-file resolution](https://github.com/prettysmartdev/aw/blob/865cf6d931f9a43afaf596b4e7cff790016e0c81980512c5772d9329229ddce4/crates/aw-data/src/resolve.rs), [saved gate approvals](https://github.com/prettysmartdev/aw/blob/865cf6d931f9a43afaf596b4e7cff790016e0c81980512c5772d9329229ddce4/guest/components/aw-gate-ask/src/lib.rs), [OSC encoding](https://github.com/prettysmartdev/aw/blob/865cf6d931f9a43afaf596b4e7cff790016e0c81980512c5772d9329229ddce4/crates/aw-cli/src/osc.rs).

## Pass A contract record (frozen in P0)

This section is the contract every Pass A step implements. The normative text is
in `aspec/architecture/design.md` ("aw (agent-wasm) built-in"),
`aspec/architecture/security.md` ("aw manifests", "aw settings profiles", the aw
paragraph of the `HostAgentPinger` exception) and `aspec/uxui/cli.md` ("The aw
built-in"). Where this work item and those files disagree, fix the disagreement
before writing code.

| Item | Frozen value |
|---|---|
| Reviewed upstream source | aw `865cf6d931f9a43afaf596b4e7cff790016e0c81980512c5772d9329229ddce4` (main; workspace version string still `0.2.0`). Source review only. Record any newer baseline used here. |
| awman baseline | `18d01bc5bef8` reviewed for the issue; P0 inspected the tree at `c148bcada`. |
| Shipped-release dependency | aw v0.3.0, **not published**. No checksum or digest is invented, v0.2.0 is never a stand-in, no rolling tag, no development-build fallback. Publication blocks final qualification and merge only. |
| Version ownership | `aw.cli_version = None`. No `CliMajorRequirement`, no minimum-version admission, no host probing. Users own the version through `.awman/Dockerfile.aw`; aw's own unknown-flag/`requires` errors are passed through unchanged. |
| Native chat | Default transport. Never `-s`/`--stdio`. |
| Manifest selection | New session: explicit `-m`/`--manifest`/`--manifest=` → `AW_MANIFEST` (path if it contains `/` or ends `.toml`, else a name in the selected aw home) → `aw.toml` in the actual guest cwd → host home `manifests/default.toml`. Paths are container paths resolved through the admitted mapping. Resume: the recorded manifest only. |
| Trust key | awman trust store key `AwManifest { workspace, manifest }`: canonical root of the invoking checkout (binding root in a named project) + repo-relative manifest path (`host:<path>` for a host manifest with workspace-controlled inputs). Stored in a separate file `trusted-aw-manifests.json`; never satisfied by, and never satisfying, a custom-agent approval. |
| Trust binding | Decision D1 below: one in-memory snapshot is reviewed, approved and transcribed into aw's own approval record; aw is started through `AW_MANIFEST` (never `-m`) so the loader compares what it loads with what was reviewed. Unpinned workspace-local components are refused. |
| Host ping | `["aw", "-p"]` through the existing `HostAgentPinger` and its existing `ready` trigger only. No new trigger, no second mechanism, no host `aw check`/`trust`/`init`, no credential-refresh registration. A definition-selected ping environment policy removes `AW_MANIFEST`, `AW_HOME`, `AW_STATE_DIR`, `AW_DATA_DIR`, `AW_CACHE_DIR`, `AW_LOG_FILE`, `AW_FORK`, `AW_DEV_COMPONENTS`, `AW_PROGRAM_STATUS` and every `XDG_*_HOME`, validates that the host-owned setup and its local dependencies are outside the excluded roots, and spawns nothing when that cannot be established. |
| Profile exclusions | Retained aw profiles hold validated (re-serialised) `session.json`, `conversation.jsonl` and `blobs/` only. Never: manifests, plugins, forks, locks, trust records, logs, plugin data, compiled cache, or any `hooks/` state (so no `always-by-origin`, no skills `allowed`/`pending`). Decision D2 below. |
| Automation | Best-effort terminal automation only (OSC 7501 root records). `--automation=require_full` → `status_support_insufficient`. No structured headless automation, no native lifecycle channel. Plain `-p` and `-p --resume ID` are ordinary text one-shots. |
| Modes | `--yolo` → `--approval allow-all`. `--auto` and `--plan`: strict refusal (plan names `--read-only-workspace`). Tool allow/deny lists: fail closed, including `agents.yolo.disallowedTools`. |

## Implementation details

### 1. Agent definition and argv

Add one arm in `src/engine/agent/first_party.rs`, reserve `aw` in `FIRST_PARTY_AGENT_NAMES`, and route all consumers through that definition.

| Field / capability | Value |
|---|---|
| `display_name`, interactive entrypoint | `aw`, `["aw"]` |
| Interactive seed | `Flag("--message")`; never a positional manifest argument |
| One-shot | No separate non-interactive flag; `headless_prompt_flag = -p`, prompt in argv |
| Output | `Text`; final answer on stdout, tool activity on stderr, no structured `step_activity` |
| Model | `SpaceArg` for `--model` |
| Yolo | `--approval allow-all` |
| Auto / plan | No equivalent; strict refusal, with a reason and `--read-only-workspace` guidance for plan |
| Tool restrictions | No allowed/disallowed-tools flags; preserve the existing fail-closed rule, including `agents.yolo.disallowedTools` |
| System prompt | New append-as-one-flag-value mode: one argv element `--append-system=TEXT` |
| Additional directories | `Flag("--add-dir")` |
| Settings | Private copies of the supported active aw config roots; see below |
| State | Private `.local/state/aw`, selected with `AW_STATE_DIR` |
| Skills / repo discovery | Delivered `~/.agents/skills`; discovery `.agents/skills`, `skills` |
| Credentials | No credential file source or implicit `auth_env`; `ApiKey` / `Env` / `Caller` route |
| Host ping | `["aw", "-p"]` through the existing `HostAgentPinger`, with the restrictions below |
| Resume | `--resume`, `Separate`, `Options`, `no_auto_continue: true`; exact ID only |
| Automation / history | New `AutomationAdapterKind::Aw` and `HistoryIdentity::Aw` |
| `cli_version` / ACP | `None` / `false` |

The new system-prompt mode must append raw text without a replacement preamble or Codex's `key=text` wrapper. Leading `-`, quotes, Unicode and newlines stay one argument. Bound the **encoded flag plus value and terminating NUL**, not just the text, below the Linux per-argument limit; report a typed usage error rather than an OS spawn failure. Also preserve existing aggregate argv limits and the >64 KiB initial-task spill to `/awman/prompts/`.

`--model`, `--approval` and `--append-system` are hook flags. A manifest can remove the hook or hide the setting's flag. Preserve aw's named unknown-flag/configuration error; never omit a requested mode, project description or read-only notice and continue. Do not add host-side probing or a version gate to discover this.

Native `--message` follows aw's slash-command behavior: a recognized `/command` runs it; an unknown slash word with following text is a message; a lone unknown `/word` fails. `-p` is plain task text. Guarded automation remains task-only and rejects leading `/` through its adapter. User flags that conflict with the selected chat/headless route, resume ownership or permission mode must go through shared conflict validation; never silently change transport or deliver a task twice.

### 2. Setup, manifest selection and credentials

aw has no login. Setup is a manifest, usually created by the user running `aw init`; authentication is whatever environment variables its model hook reads. awman ships no runnable default manifest and does not run first-use setup in a container.

For a **new** session, resolve the effective choice before launch:

1. Explicit `-m` / `--manifest` in the effective agent flags, including `--manifest=…`, with its configuration provenance.
2. Explicit `AW_MANIFEST` from the effective launch environment: it is a path if it contains `/` or ends in `.toml`, otherwise a named manifest under the selected aw home.
3. `aw.toml` in the actual guest working directory, not a parent or another repository. After awman approval, deliver the admitted path explicitly through awman-owned `AW_MANIFEST` with a seeded approval record, never `-m` (decision D1), so aw does not ask the same startup trust question again for unchanged bytes.
4. The selected host aw home's `manifests/default.toml`, privately copied into the guest.

The built-in does not synthesize `aw run <NAME>` from positional flags; users can select a named manifest with `AW_MANIFEST` or its `-m` path. Parse selectors as argv, not substrings; handle duplicates/conflicts consistently with aw's parser. A missing explicit target is an error, never a fallback. A path is a **container path**: resolve it through the admitted workspace/settings/explicit overlay mapping, not by treating it as an arbitrary host filename. If its source cannot be inspected safely, refuse with the path and the supported remedy. Image-only custom manifests must not silently bypass the repository-input trust checks; the initial implementation can explicitly refuse uninspectable selections rather than claim they were approved.

For **resume**, use the separate recorded-manifest flow below. In particular, absence of a new-session default is not itself a reason to refuse a valid resumed session.

When no new-session manifest exists, refuse before image preparation or agent creation on every launch route, with exit class 2 and guidance to run `aw init` on the owning host or select an inspectable manifest. Mention both supported homes and `.aw` precedence. `ready` reports this setup problem but retains its existing preparation behavior; ordinary launch admission is stricter than image preparation.

Inspect secret-reference shapes recursively in hook config: a table with only `env = "NAME"` and optional `format`. Compare names to the environment that will **actually** reach this launch after overlay resolution; never read or log a value merely because a manifest names it. Warn if a reference is not delivered; distinguish an absent overlay from an explicitly selected but unset variable. Continue, because the hook may have been removed or may not be used. aw's AW0114 remains the execution failure for a required missing secret. Parsing for this diagnostic neither evaluates the manifest nor runs components.

Keys enter only through existing user-authorized `env(NAME)` / secret overlays. `AW_REGISTRY_AUTH` is needed only for a private registry. For API/worker/squad execution, setup and environment belong to the process owner executing the job. Preserve queued-project admission's existing refusal when a job would deliver host settings; an aw-specific path must not evade it.

### 3. Manifest trust and provenance

A workspace manifest selects code that can receive delivered keys. Approval applies even when `-m` or `AW_MANIFEST` selects it explicitly; aw's own exemption for explicit `-m` is not an awman authorization.

- Extend `data::fs::agent_trust` with a distinct manifest key binding the approved workspace identity and manifest-relative path. Version/migrate persisted entries without treating an old custom-agent approval as a manifest approval. Corrupt, unknown or changed records remain untrusted.
- The review binds exact manifest bytes, its **matching sibling lock** (`aw.toml` → `aw.lock`, `other.toml` → `other.lock`), local component inputs, local plugin trees and referenced process configuration. A plugin is a directory tree, not just `plugin.json`; executable mode changes matter. Record absence as well as presence so creation of a previously missing lock or dependency invalidates approval.
- Resolve component paths relative to the manifest and process-hook `config.file` through aw's fs-grant mapping. A relative process config file is relative to the first fs grant, not necessarily the manifest directory. Include the effective repository/project agent flags that select or redirect the manifest. Do not assume all code-bearing files live beside `aw.toml`.
- Use bounded, descriptor-relative no-follow readers and the existing trust-class rules. Refuse escaping links, hard links, special files, unbounded/unsupported dependency layouts and sources outside authorized mounts. Upstream's new explicit-manifest symlink-following behavior does not weaken awman's host-read rules.
- Show the escaped manifest, dependency paths and digests through the shared review flow, without resolved secret values. Read/revalidate the **actual execution worktree**, while ordinary awman configuration still comes from the invoking checkout as specified. Revalidate at each workflow step and retry, including changes between review, preparation and execution. A final path-only stat or an earlier hash is not proof that the bytes aw will load were approved; delivery must bind to the reviewed inputs. The implementation proof for this is a merge gate, described in step P2.
- Interactive denial cancels; do not fall back to the host default. Unattended/JSON/API/worker/squad routes fail closed (exit class 2, HTTP 403 for trust refusal), with an interactive `awman ready --agent aw` review remedy. `--yes` and `--yolo` grant no trust.
- A host-owned manifest is privately seeded without repository approval, but any workspace-controlled executable dependency it references still needs workspace approval. No blanket exemption based solely on the top-level manifest's location.

awman does not merge manifests, remove gates or widen grants. After launch, aw retains its own reload and widening-approval behavior. Changes the agent makes to a repository manifest and lock remain ordinary workspace edits, subject to fresh approval on the next launch.

**Decided (D1).** The manifest key lives in its own store file, so no existing entry is migrated or reinterpreted. Delivery binds through aw's own load-time approval check against an awman-seeded record, started through `AW_MANIFEST` and never `-m`; a workspace-local component that is not pinned by the sibling lock or the hook's `sha256` is refused. See "Design decisions".

### 4. Host readiness ping

Only `HostAgentPinger` may run aw on the host, for its existing authorized readiness trigger. Add no trigger, helper process, host `aw check`, `aw trust`, `aw init` or launch-time fallback. This API-key agent has no credential-refresh work to register. Keep the fixed greeting, bounded timeout, empty private cwd and validated first-party executable outside every checkout; include `aw` in installed-program resolution and test-process protections.

**Empty cwd alone is insufficient:** the pinger currently supplies `EnvSnapshot::spawn_env()`. `AW_MANIFEST`, `AW_HOME`, XDG overrides and `AW_DEV_COMPONENTS` can select repository configuration or code even from an empty cwd. Add a definition-selected ping environment/preflight policy through the existing pinger: remove launch/repository selectors and developer-component overrides, select only validated host-owned setup, and reject relocation or local code dependencies into excluded checkout roots. Retain only the host setup/authentication inputs required by this ping. Do not carry session flags or overlays into it. If safety cannot be established, report the host check unavailable and spawn nothing; never substitute a permissive invocation. Test this with a fake executable and hostile selector values.

The check is one short model request using the configured model; aw has no universal cheaper model to pin. Failure text should say `aw: error (run aw on this machine to see why)`, not assume an authentication failure. Report manifest/missing-variable diagnostics as part of `ready`, but preserve `ready`'s existing image-preparation semantics. `--prepare-only` runs none of these checks or pings.

### 5. Settings, paths, directories and skills

Seed only the supported active config selection: `~/.aw` when it exists, otherwise `~/.config/aw`. Select `manifests/` (including sibling `.lock` files and manifest-local components) and `plugins/`, subject to `agents.hostSettings` budgets/exclusions and safe-copy rules. Do not copy host state, history, logs, trust, plugin data or compiled cache. Do not create a previously absent `~/.aw` mount and accidentally hide an XDG setup. A present but empty `.aw` still wins; do not fall through to XDG.

The initial integration does not automatically discover relocated `$AW_HOME` / `$XDG_CONFIG_HOME` host trees. Diagnose and document this limit instead of copying an arbitrary environment-selected directory. Explicit guest selectors must still resolve through the validated launch mapping. Keep source selection, diagnostic inspection, preflight and actual staged selection consistent, including user exclusions that remove the default manifest.

Each launch gets private writable state at `.local/state/aw` via `AW_STATE_DIR`. Profiles use this same stable guest location. Pin the image cache/data locations explicitly so `.aw` cannot hide them. With profiles, refuse conflicting `--state-dir`/`AW_STATE_DIR` and other selectors that would move owned history outside the profile's root; do not report a resumable profile while aw wrote somewhere else.

| Host-manifest input | Container behavior / guidance |
|---|---|
| `{cwd}` | Actual selected guest working directory. |
| `{home}/…` | Guest home; delivered skills exist at `~/.agents/skills`. Other paths need authorized mounts. |
| Absolute host fs grant | Not automatically mounted. Use an explicit authorized `dir(host:guest:ro)` at the required guest path; never widen to a parent. |
| Relative component under copied config | Works if the selected safe copy contains it. |
| Absolute/local component elsewhere | Move it under the copied configuration and use a relative reference, publish it, or mount its directory explicitly. |
| Registry component | Uses the manifest's lock/pin; only warmed digests avoid fetching. |
| Native program / MCP server | Must be installed in `.awman/Dockerfile.aw`; a host executable is not copied or run. |
| Shell env grant | Names only variables actually delivered; an `env()` overlay does not automatically grant the shell access to that variable. |
| Local model URL | `localhost` is the container. Use the runtime's supported host address and matching network/http grants. |
| Role paths | CLI flags beat `AW_*` variables, which beat manifest state/data paths. Reserve profile-owned state as above. |
| Newer hooks / `requires` | Preserve aw's error; users own their Dockerfile version and rebuild the image. |

Pass project extra repositories and setup directories through the existing `AdditionalDirsMode`. Also add `/awman` once when a launch actually tells the agent to use mounted context, spilled prompts, a work item, output or other required awman-managed files there. Derive this from the final mount/delivery plan, not the provider name in frontends. Create the guest directory, deduplicate it and never add unauthorized host mounts. Without `{add-dir}` opt-in, aw refuses with AW0162; preserve the failure. Runtime read-only mounts remain read-only regardless of hook grants.

`aw init` offers file access; accepting it adds `tools-fs` with `{add-dir}` and a `context-system` hook reading `AGENTS.md` in cwd. It does not grant that hook every additional repository's instructions automatically. Init optionally adds `tools-manifest`, but **does not add shell tools or skills**. User setup instructions must show adding `aw:tools-shell@0.3` for commands/tests and `aw:skills@0.3` with appropriate fs grants for delivered/repository skills. Mounting skills does not activate a missing hook. Do not rewrite the user's manifest to install these capabilities.

### 6. Edits, forks and read-only workspaces

- Changes to the private host-settings copy do not change the user's host setup and are discarded at the end of that run.
- Repository `aw.toml`/lock edits remain workspace edits. A subsequent unattended step fails if approval is stale.
- `AW_FORK=true` / `--fork` creates a named manifest in private config only on the first accepted manifest write. Before that, the session still uses/watches the original; it is not immediate isolation from another session's edits. After creation, subsequent manifest edits target the fork. Document both the benefit and this limitation.
- awman's history-only profile does not retain fork manifests. A session recorded against a discarded fork cannot be promised cross-container resume: fail clearly and tell the user to preserve an equivalent named manifest in host setup, or use a new session. Never silently substitute the original manifest or export executable config into a profile.
- A read-only repository requires a complete, current sibling lock. `aw check` succeeding alone does not prove lock completeness. Pin with `aw update` before committing the lock. Runtime/session/plugin-data writes must stay in private writable locations; cover manifests that attempt to write elsewhere.

### 7. Image and release artifacts

Add `templates/Dockerfile.aw` on the shared base and register its embedded/downloaded template. Use the published static `aw-<version>-<x86_64|aarch64>-unknown-linux-musl.tar.gz`, with a reviewed per-architecture SHA-256 and an explicit unsupported-architecture error. The shipped default targets v0.3.0; users can change their Dockerfile. Before publication, finish the template and all preparation/verification logic. Keep unavailable release pins explicitly marked and inventoried in the draft handoff; the unpinned build must stop with a clear error before downloading or executing an unverified artifact. Do not invent checksums, use v0.2.0 as a stand-in, resolve a rolling tag, or silently fall back to a development build. Hermetic tests must exercise the final pin-validation path with controlled fixtures without needing unpublished assets. Smoke checks prove the selected template's behavior, not a new readiness/launch version policy.

Prepare components as the final guest user, with a fixed private `AW_CACHE_DIR=/home/awman/.cache/aw` and `AW_DATA_DIR=/home/awman/.local/share/aw`. Warm all five defaults (`driver-default`, `input-stdin`, `context-basic`, `gate-ask`, `output-cli`), both starter models, `tools-fs`, `context-system`, optional starter `tools-manifest`, plus `tools-shell` and `skills`. Use temporary preparation manifests with complete, reviewed component pins; delete the manifests/locks and any preparation-only state in the same layer. The image must contain **no runnable user/default manifest, trust approval or secret**.

`aw check -m` warms a complete committed lock without modifying it. `aw update -m` pins/updates and also prepares; use it deliberately when constructing the reviewed preparation lock, not as an unnoticed rolling-tag update during a reproducible build. Neither needs a model API key. Check the published component catalogue at release time rather than assuming development/local components represent the release. Cache compilation is per aw engine version and CPU architecture; build/test each Linux architecture, and document recompilation after a version change. A different uncached component digest still needs registry access.

Create `/awman` and `~/.agents/skills`, use a UTF-8 locale, and verify guest UID/home/cache ownership on every runtime. Builtin restricted-network users need provider destinations and, for cache misses, registry destinations. Do not fetch private registry credentials into a layer; use existing build-secret mechanisms when explicitly needed.

### 8. Status, automation and cancellation

Add `AutomationAdapterKind::Aw` with bracketed-paste task delivery, `/` as a command shortcut, and an explicit `NativeLifecycle::None` override. The generic `Osc7501` adapter cannot supply task delivery/resume, and the provider-adapter default would incorrectly claim a guest lifecycle channel.

Consume OSC through the existing parser/state machine, never terminal prose. aw emits `app=aw` root records for `idle`, `working`, `blocked:kind=permission|question`, `done`, `error`; its clear record is **`7501;state=clear` without `app=aw`**. Cover the app-less clear and split records. `-p` and `-s` emit no program status. `AW_PROGRAM_STATUS=off`, manifest `program_status="off"`, or `osc="off"` can suppress it; `osc="off"` wins over the environment override.

Preserve existing workflow semantics: after work has begun, idle/done can drive the configured completion countdown; blocked never counts as success or advances a step; unattended blocking follows the existing timeout/failure policy; error and process exit remain failures. Silence fallback for ordinary terminal workflows is not correlated evidence for guarded automation. `allow-all` approves tools, not manifest widening or every question. Ctrl-C must remain cancellation, with owned process cleanup, not a successful turn.

Advertise best-effort terminal automation only. `--automation=require_full` fails with `status_support_insufficient`; structured headless automation remains unavailable. Ordinary one-shot text execution and `-p --resume ID` are separate capabilities. The current automation declaration couples headless resume to structured output; separate those declarations where necessary so plain exact-ID resume is truthful without claiming structured headless turns or a native event channel. Preserve all other adapters' contracts.

### 9. Resume and sanitized profiles

`--agent-session ID --settings-profile NAME` accepts an exact ID owned by that profile; never `last`, a prefix, or an arbitrary ID from another history tree. Pass `--resume ID` without replaying the previous message. Profile selection and mutation remain local-owner only.

aw stores `sessions/<uuid>/session.json`, `conversation.jsonl`, `blobs/`, and per-hook state under `hooks/`. The small `session.json` records version, ID, cwd, manifest path/name/chosen and driver identity; it is executable-selection input and is untrusted guest data. Discover IDs from canonical UUID directory names with the expected record present, without decoding large transcripts/blobs. Separately parse and validate bounded session metadata when needed for resume. Reject unknown schemas, mismatched IDs, malformed/escaping paths, unsafe links and excessive metadata. A multi-megabyte conversation/blob must not fail because the generic session-ID scanner tries to parse every file as a small JSON record.

Before resume, resolve the recorded manifest through the current authorized mapping and fresh host config copy, then run the same trust checks as for a new launch. Explicit `-m` must designate that same manifest or fail; do not inject the new-session default. Changes of cwd are supported only within the current authorized workspace; additional directories are given again. Never use `manifest.chosen` from guest state as awman approval, and never follow an arbitrary host path from `session.json`. Stable guest paths are required across profile runs; unmappable paths fail with a recovery message.

Keep manifests/plugins **outside** retained profile snapshots. Extend `profile_settings_overlays` using definition-selected behavior so an aw profile's history mount coexists with a fresh private copy of current host manifests/plugins. That delivery must participate in host-settings budgets, exclusions, ownership checks, cleanup and queued-job admission; no unaccounted provider special case.

Do not allowlist the entire `sessions/` tree unchanged. Add an aw profile sanitizer/selection policy covering validated metadata, conversation/blobs and only qualified hook state. In particular, the default gate stores permissive “always” state under its hook's `always-by-origin` key; it must not survive a retained snapshot/import, including when the hook is renamed. Apply current secret redaction and safe-copy limits. Unknown hook state is not automatically harmless history: retain only qualified layouts, and refuse when a restrictive policy cannot be preserved safely. Purge excluded state from a stopped run before it can persist in a closing profile, as existing profile rules require. Document that resumed awman profiles ask again instead of inheriting aw's native “always” approvals.

Keep the existing profile layout identity, leases, confirmed-runtime-cleanup requirement and failure recovery. No host sessions are seeded implicitly. An interrupted/failed export keeps the previous good generation and must not advertise unsafe or unavailable history as resumable.

**Decided (D2).** No hook state is retained in Pass A; qualification decides only whether dropping it is safe, and a session with unqualified hook state is refused rather than weakened. `session.json` is re-serialised from validated fields. See "Design decisions".

## Design decisions (resolved in P0)

Both merge-gating designs are decided. Full text, layering, error codes and the
complete regression lists are kept with the workflow notes
(`design-p2-trust-binding.md`, `design-p5-profile-sanitizer.md`) and are restated
normatively in `aspec/architecture/security.md`. The summaries below are the
record for this work item.

### D1 — Reviewed-byte delivery: loader-verified approval (P2)

**Problem.** The guest sees the live, writable workspace. Hashing the manifest,
approving, then passing `-m <workspace path>` lets another writer replace the
bytes before aw opens them, and upstream skips its own approval for `-m`.
A private staged copy as the load source forks edits and breaks manifest-relative
paths; read-only nested mounts make the manifest read-only; writable file mounts
break aw's atomic rename.

**Decision.**

1. Admission reads every input **once** into memory with bounded,
   descriptor-relative, no-follow readers (`data::fs::safe_tree`, workspace as
   `GuestWritable`, host home through the private staged copy). Those bytes are
   hashed, shown in the review, recorded in awman's approval and used in step 3.
   Nothing is reopened for approval.
2. The inventory digest is checked against awman's manifest trust key. Missing
   or different: shared review (interactive) or fail closed (`aw_manifest_untrusted`,
   exit 2, HTTP 403) on every other route. `--yes`/`--yolo` grant nothing.
3. awman writes aw's own approval record (`path`, `manifest`, `lock`, `plugins`,
   `files`) from the same snapshot into a private per-launch carrier mounted
   read-only at aw's trust-store directory in the guest.
4. awman starts aw with awman-owned `AW_MANIFEST=<absolute guest path>` and never
   `-m`. Upstream treats that route as "not chosen" and compares the bytes it
   loads with the record before anything is fetched, compiled, written or run.
   User `-m`/`--manifest`/`AW_MANIFEST` tokens are consumed by selection and not
   forwarded; relocation variables (`AW_HOME`, `XDG_CONFIG_HOME`,
   `XDG_STATE_HOME`, `AW_DEV_COMPONENTS`) in the launch environment are refused.
5. The admitted selection is a sealed value (`AdmittedAwManifest`) that launch
   requires, so a later flag, env or overlay change cannot pick another manifest.
   A second snapshot immediately before runtime create must have the same digest
   (`aw_manifest_changed` otherwise); this is an early error, not the binding.

**Guarantee.** aw starts hooks only if what it loaded is byte-identical to the
reviewed snapshot, or differs only by a change aw's own classifier treats as
non-widening (the same change a running agent may make after launch, under the
same classifier). A widening difference makes aw ask (terminal chat; automation
sees `blocked:kind=question`) or exit AW0152 (non-terminal) before any hook
starts. Any byte difference invalidates awman's approval for the next launch,
step or retry.

**Limits accepted and visible.**

- This replaces the issue's "pass the admitted path explicitly [with `-m`]":
  the path is still explicit and unchanged bytes are not asked about again.
- A workspace-local `path` component that neither the sibling lock nor the
  hook's `sha256` pins is refused (`aw_manifest_unpinned_component`): aw would
  pin whatever it found on first load. Registry components may be unpinned.
- The record format, the plugin tree digest and the "not chosen" route are
  upstream internals read from source. A mismatch fails closed (aw asks or
  refuses). Pass B confirms them on the published binary (handoff item 5).

**Regression anchors** (ids used in tests and the acceptance matrix):
`aw-trust-selector-precedence`, `aw-trust-sibling-lock`, `aw-trust-process-config-mapping`,
`aw-trust-plugin-tree-exec-bit`, `aw-trust-digest-change-classes`, `aw-trust-seeded-record-golden`,
`aw-trust-store-isolation`, `aw-trust-all-routes-refuse`, `aw-trust-stale-after-change`,
`aw-trust-replacement-race`, `aw-trust-concurrent-edit`, `aw-trust-review-from-snapshot`,
`aw-trust-review-cancel`, `aw-trust-delivery-env-not-m`, `aw-trust-actual-worktree`,
`aw-trust-unpinned-component`, `aw-trust-unsafe-inputs`, `aw-trust-host-manifest-workspace-deps`,
`aw-trust-overlay-masking`, and (Pass B, published binary) `aw-trust-real-widening-refused`,
`aw-trust-real-unchanged-no-question`, `aw-trust-real-edit-reapproval`.

### D2 — Profile sanitizer and bounded session metadata (P5)

**Decision.**

1. **Retained set (allowlist).** Per session: `session.json` re-serialised from
   validated fields with `manifest.chosen = false`; `conversation.jsonl` (header
   checked, streamed, redacted); `blobs/<sha256>`. Nothing else. No `hooks/`
   state is retained in Pass A; the sanitizer has a per-key retain action for a
   later, separately reviewed layout.
2. **Hook state: drop or refuse.** A non-empty `hooks/<hook>` directory may be
   dropped only when it is *qualified*: the decoded hook name is a hook of the
   manifest admitted for that run (a kept default hook, an `aw:<component>@…`
   source, or a plugin-derived `<plugin>:skills`/`<plugin>:mcp`), the component is
   in the qualified table (`gate-ask`: `always-by-origin`; `skills`: `active`,
   `allowed`, `pending`; `context-system`: `warned`) and every key is in that
   component's key set. Identity comes from host-validated bytes, never from
   guest state, so a gate renamed in the manifest is still recognised.
3. **Unqualified state refuses the session, not the export.** A session with any
   unqualified hook state (custom component, `path`/`oci://` source, a hook
   added or renamed during the run, an unknown key) is not retained and never
   advertised as resumable; the export reports `aw_hook_state_unqualified` with
   the escaped hook and key names. Resuming it later is
   `native_resume_unsupported`. Nothing restrictive is silently dropped, and no
   permissive state is kept.
4. **Same sanitizer in three places:** export of a stopped run, the stopped-run
   purge before a closing profile can persist, and entering a run from a
   retained generation (a generation containing anything outside the retained
   set is refused, never repaired). A final assertion fails the export if any
   `hooks/` directory or a file named `always-by-origin`, `allowed` or `pending`
   remains. Leases, generations, confirmed runtime cleanup and "keep the previous
   good generation" are unchanged.
5. **Bounded metadata.** Discovery lists canonical lowercase UUID directories
   that contain a regular single-link `session.json`, without opening it or any
   transcript. Validation reads `session.json` with a 16 KiB bounded no-follow
   reader and rejects unknown versions, mismatched IDs, duplicate keys, relative
   or non-normalised or control-character paths, paths outside the guest
   workspace/aw config roots, bad names and digests.
6. **Resume.** Exact ID from the selected profile only. The recorded manifest is
   mapped through the current launch (workspace → execution worktree; aw config
   → this launch's fresh private host copy) and then goes through D1 admission.
   Explicit `-m` must name the same manifest. A discarded fork or unmappable path
   is refused with recovery text; the original manifest or the new-session
   default is never substituted. A profile launch refuses selectors that move
   state (`--state-dir`, `AW_STATE_DIR`, `[aw.paths]`).
7. **Fresh settings beside history.** `profile_settings_overlays` becomes
   definition-selected: aw profiles mount history and still stage the ordinary
   private copy of host `manifests/` and `plugins/` through the same selection
   function, so budgets, exclusions, ownership checks, cleanup and queued-job
   admission apply.

**Regression anchors:** `aw-profile-discovery-exact-uuid`, `aw-profile-metadata-malformed`,
`aw-profile-metadata-unsafe-files`, `aw-profile-qualification-table`, `aw-profile-gate-state-dropped`,
`aw-profile-renamed-gate`, `aw-profile-midrun-hook-refused`, `aw-profile-unknown-state-refused`,
`aw-profile-large-transcript`, `aw-profile-purge-stopped-run`, `aw-profile-tampered-generation`,
`aw-profile-resume-exact-id`, `aw-profile-resume-manifest-mismatch`, `aw-profile-resume-discarded-fork`,
`aw-profile-fresh-settings`, `aw-profile-state-selector-conflict`, and (Pass B)
`aw-profile-real-fresh-container-resume`.

### Open engineering risks after P0

None is unresolved at the design level. The remaining risks are the upstream
assumptions D1 and D2 list (confirmed only by Pass B on the published binary) and
ordinary implementation risk in P1–P7.

## Ordered implementation plan

P0 is complete (boxes ticked below); every other box is outstanding. P0 supplies the contract, fixtures and design decisions, and no implementation or test evidence. Keep this issue as the top-level checklist; Agent A creates the repository work item from `aspec/work-items/0000-template.md` when implementation starts and links it from the draft PR.

**Pass A — implement now.** P0–P7 below are the first agent's scope except for the explicitly identified published-artifact checks. Work from the reviewed immutable upstream source baseline above; record any newer baseline used. No need to wait for publication to start or open the draft.

### P0 — Freeze the contract and fixtures

- [x] Update the work item and relevant `aspec/architecture/design.md`, `security.md`, `uxui/cli.md` before code. Record the reviewed upstream SHA, shipped-release dependency, version ownership, profile exclusions, ping policy and trust contract above.
- [x] Capture small synthetic fixtures for manifests, locks, session metadata, gate state, OSC and errors based on upstream source. Do not use real HOME, keys or host aw. Identify existing test suites/gates and add acceptance-matrix anchors where required.
- [x] Resolve the implementation proofs in P2/P5 before claiming the issue has no open engineering risks. Record the selected designs and their regression cases in the work item.

**Exit:** a coherent spec and fixtures; no version-policy exception or host-agent mechanism added.

### P1 — Shared definition, delivery and catalogue support (after P0)

- [ ] Implement the built-in, appended-value prompt mode, strict mode/conflict rules and required additional-directory delivery in `engine::agent::{definition,first_party}` and the shared option builders.
- [ ] Register the reserved name, help/completion/catalogue entries, template identity, auth/settings paths and credential route. Audit `data::automation`, `data::templates`, `data::fs::auth_paths`, `command::dispatch::catalogue::core`, and every exhaustive adapter/profile match. Replace misleading fixed-agent-count prose.
- [ ] Extend existing argv/catalogue contracts for interactive/headless/seeded/resumed launches, leading `-`, slash input, long text, strict refusals and absence of implicit stdio.

**Exit:** production option building is correct against fakes; existing agents retain their behavior.

### P2 — Manifest admission, trust and host checks (after P1)

- [ ] Add typed manifest-selection/provenance and dependency-inventory data, bounded Layer 0 readers, Layer 1 staging/inspection, and one Layer 2 admission/review flow used by chat, prompt, workflow, ready and daemon/worker/squad launch paths.
- [ ] Implement the trust-store key/schema change and owner-only review; verify the actual worktree and per-step inputs. Carry the admitted selection through build and launch so a later selector/env/overlay change cannot choose another manifest.
- [ ] Prove reviewed-byte delivery under file replacement and concurrent edits. Reuse existing pinned-input/staging contracts where possible. If preserving writable repository manifests requires a new binding mechanism, specify and test it before enabling automatic `-m`; do not ship a hash-check-then-reopen race or silently make manifests read-only/forked.
- [ ] Add missing-setup and secret-name diagnostics with the distinct `ready`/`--prepare-only` semantics. Share final environment/selection with actual overlay delivery.
- [ ] Add the existing pinger's definition-selected aw environment policy and excluded-root validation; extend first-party executable lookup and fake-process agent denylisting. Verify no unsafe selector reaches the host child and no new trigger exists.

**Exit:** unapproved/changed/uninspectable executable inputs cannot reach launch; unsafe host ping inputs spawn nothing; every unattended route fails without prompting.

### P3 — Private settings, mount integration and image (after P1/P2)

- [ ] Implement active-home selection and safe host settings copies, fixed private state, skills delivery, `/awman` access when needed, and profile-independent ownership/cleanup.
- [ ] Complete the Dockerfile, architecture selection, archive verification, full cache-preparation manifests/lock structure, ownership and same-layer cleanup. Test preparation and fail-closed missing-pin handling with controlled fixtures. Record every unpublished archive checksum/component digest at its exact file/key location for Agent B; only final published values and their real build proof wait.
- [ ] Exercise both home layouts, exclusions/budget failures, named-project additional repositories, custom guest home/UID, read-only mounts and cleanup on preparation failure.

**Draft exit:** complete preparation logic covers the full default/starter component set; tests prove no setup/secret/trust material is baked in and ordinary runs receive exactly the admitted settings and mounts. The missing published pins and actual cache/build qualification are explicit Pass B blockers.

### P4 — Lifecycle and automation (after P1, integrated with P2/P3)

- [ ] Implement the Aw adapter, truthful capabilities and any separation of text resume from structured headless turns.
- [ ] Replay upstream OSC forms through production observation/workflow paths: startup idle, work/done, permission/question blocking, error, app-less clear, suppression and cancellation. Exercise guarded delivery and full-status refusal.
- [ ] Verify TUI/CLI/daemon/API/squad presentation uses shared results and contains no aw-specific screen matching or invented structured events.

**Exit:** no premature completion, no blocked-step advancement and no claim of native correlated lifecycle support.

### P5 — Profile retention and exact resume (after P2/P3/P4)

- [ ] Implement `HistoryIdentity::Aw`, record validation, authorized recorded-manifest resolution and stable guest paths. Cover explicit mismatch, missing recorded manifest, changed approvals and discarded forks.
- [ ] Qualify the reviewed-source default/starter hook state layouts using small synthetic fixtures now; implement explicit selection/sanitization for profile export/import and stopped-run cleanup, removing permissive approvals. For unsupported custom hook state, give a precise refusal where policy cannot be preserved; do not silently weaken it.
- [ ] Add fresh-host-settings delivery alongside the profile history mount and preserve existing lock/generation/recovery semantics.
- [ ] Prove fresh-container resume through production interfaces using fake aw now, and implement the real-container test now for Agent B to run with the published binary. The history must continue without replaying a task or carrying an old “always” grant.

**Draft exit:** exact resume and sanitization are implemented and proved against the reviewed-source fixtures; unsafe/unsupported histories fail explicitly and no executable configuration enters the retained profile. Requalification of the published session/hook layouts and real-binary resume belong to Pass B.

### P6 — Cross-route tests and runtime qualification harness (after P1–P5)

- [x] Implement and register the complete unit/component/boundary/guest test coverage in the tier table below. Extend `ci/gates.toml`, `ci/acceptance-matrix.toml` and generated registration outputs as required. Runtime test bodies, assertions, cleanup, fixture acquisition and commands must be ready before handoff, not TODOs for Agent B.
- [x] Run `make check`, `make test`, `cargo xtask gates check`, `cargo xtask matrix check` and relevant existing parity suites. Record exact commands, source commit and evidence locations. Fix product/test failures now.
- [x] Implement both Linux architecture template checks: no-key preparation, complete pins, registry-blocked warm-cache loading, unsupported manifests, no final default manifest and correct guest ownership.
- [x] Implement released-aw interactive and one-shot journeys in Docker/Apple boundary and builtin guest suites with explicit capabilities and controlled fixture components/model endpoints. Include PTY seed/follow-up/approval/cancel, file edit, shell command, additional directories, read-only failure and fresh-container resume. Never use developer keys, real HOME or a real host agent.
- [x] Run available checks now under the registered suites and granted resources. An optional container-only build from the recorded immutable upstream source can exercise the runtime harness early; keep its inputs/evidence separate from the shipped template and label it development evidence. It cannot satisfy published-release acceptance. Do not add a second production install/fallback path for it.
- [x] Record every unavailable published-asset or platform run as blocked, with the exact prerequisite and rerun command. Do not mark tests passing, ignore them, return early, drop registration or weaken a gate to make the draft green. General harness/compile failures are engineering work, not publication blockers.

**Draft exit:** hermetic checks pass; all final runtime suites are implemented, registered and buildable with their declared toolchain/features. Executable runtime checks have evidence; publication/resource-dependent checks have an actionable blocked record. Missing infrastructure does not waive final acceptance.

### P7 — Documentation and draft PR handoff (after implementation; not blocked on P6 runtime execution)

- [ ] Complete the user-facing docs listed below, capability tables, help/generated reference updates, custom-name migration guidance and integration release-note material on the draft branch. Keep user prose factual about the implemented behavior; record pending qualification in the issue/work item/PR. Do not select an awman release version or perform a release for this task.
- [ ] Review the complete implementation against aspec, especially host execution, reviewed-input binding, profiles, version ownership and test-tier ownership. Resolve design gaps and non-release defects before calling Pass A complete.
- [ ] Commit/push the implementation branch and open a **draft PR** referencing #179. Keep it draft, leave this issue open and do not merge or enable auto-merge. The completed built-in can be registered on the draft branch; the publication hold is a merge condition, not a new permanent runtime feature/version gate.
- [ ] Include the durable handoff below in the repository work item and summarize/link it in the PR body. Review feedback can be addressed while waiting, but keep evidence tied to the tested commit.

**Draft handoff acceptance — all required:**

- [ ] P0–P5 production implementation, design proofs and hermetic regression tests are complete; no safety-critical implementation is deferred to release day.
- [ ] P6 runtime tests, capability declarations, fixture plumbing and both architecture paths are authored; P7 docs are complete.
- [ ] Local/hermetic checks pass at the recorded draft head. Other checks are recorded individually as passed, failed, blocked or not run, with reasons; a green hermetic gate is not runtime qualification.
- [ ] The remaining-work list is confined to publication-dependent pinning/contract revalidation, explicit unavailable runtime/platform evidence, final refresh/review and resulting fixes. Any additional engineering gap is clearly reported as an unmet Pass A criterion.
- [ ] The draft PR contains a usable handoff and remains draft until all final acceptance criteria are satisfied.

### Durable handoff for the follow-on agent

Record this in the work item, without secrets:

1. Draft PR URL, branch, base/head SHAs, awman work-item path and exact reviewed aw source SHA. List completed P0–P7 items and outstanding engineering issues separately from release/infrastructure blockers.
2. A release-input inventory: exact template/fixture file and key for each missing archive checksum, component digest and preparation lock; expected asset names, registry references, upstream source locations and verification procedure. Include removal of any draft-only markers or fixture overrides.
3. An evidence table: behavior/suite ID, source SHA, aw source or release identity, image digest, OS/architecture/runtime, command and required resource grants, result, retained log/report location, and blocker/remedy where applicable. Distinguish fake, source-built and published-binary evidence. Keep durable CI artifact links or committed sanitized summaries so evidence is not only in a disappearing agent temp directory.
4. Copy/paste commands for each remaining registered suite and final gates, including required features, fixture acquisition, host/toolchain requirements and `AWMAN_TEST_HOST_RESOURCES` inputs. Name Linux/macOS host roles and both Linux image architectures. If a host is not available, state that rather than inventing a destination or assuming a capability.
5. Known upstream assumptions to compare at release: argv/selector precedence, OSC forms, secret-free preparation, complete component catalogue, session schema, recorded-manifest resume, gate-state layout, additional-directory grants and fork behavior. Include the selected trust-byte-binding and profile-sanitizer designs plus their regression anchors.
6. The ordered Pass B checklist below. Do not hand off “run tests” without suite/command/evidence details.


#### Pass A handoff record (2026-12-26)

**Identity and status.** Branch `awman/179-fully-support-aw-agent-wasm-as-a-built-in-agent`; local `main`/merge-base and current HEAD: `c148bcadaec04cb42fb767009180e9ed515225ab`. Local `origin/main` was `18d01bc5bef85c4067649d1491b66face0630c3d` and was not refreshed. All integration changes are uncommitted, including untracked files; HEAD identifies the base, **not the tested implementation**. Work item: `aspec/work-items/0179-aw-agent-wasm-builtin.md`. Reviewed aw source: [`865cf6d931f9a43afaf596b4e7cff790016e0c81980512c5772d9329229ddce4`](https://github.com/prettysmartdev/aw/commit/865cf6d931f9a43afaf596b4e7cff790016e0c81980512c5772d9329229ddce4). Draft PR URL: **unmet/not yet opened**. Commit all intended changes, push this branch, open a PR referencing #179, and **keep it DRAFT**; record its URL, actual base and head SHAs here and rerun checks at that committed head. Do not merge, enable auto-merge, close the issue, or perform an awman release.

**Completed work and outstanding engineering.** P0 contract/design and synthetic fixtures, P1 definition/argv, P2 admission/trust/pinger, P3 image and private settings, P4 automation, P5 sanitized profiles/resume, P6 registered test harness, and P7 user documentation are implemented in the working tree; P6 hermetic checks and P7 security/functional review have been performed, but P7 commit/push/PR and committed-head verification remain unmet. Security review had four rounds and functional review three; the final rounds reported no further valid findings. P6 journey assertions are source-derived and have never met a real aw: first execution may reveal engineering defects and requires fixes, not a passing assumption. Windows was not compiled; host-specific qualification is pending. Security review identified two broader existing all-agent issues requiring maintainer follow-up: arbitrary `dir()` host overlays and a workspace containing awman's data home can expose sensitive writable paths. They are separate from aw publication. The sanitizer's post-selection failure and failed-export/refusal-generation failure paths lack dedicated regression tests; review records explain the latter's difficult failure setup. The real-loader replacement-race case is now part of the shared reviewed-workspace journey: the journey's `aw` wrapper replaces the approved manifest inside the container after awman's last check, and the test expects aw's AW0152 and no model request. It runs only in the real-aw tiers, so its runtime-test completeness criterion stays unmet until those have run against the released aw. No other known unresolved 0179 production defect was reported; do not count unexecuted real-runtime behavior as proved.

**Draft handoff acceptance:** P0–P5 and their hermetic regressions are implemented and passed on the reviewed working tree, not yet a recorded commit; P6 harness, capability declarations and architecture paths are authored and compile, but the specified real-loader replacement-race case is missing, so complete runtime-test coverage is unmet; P7 docs are written. Local gates passed on that working tree, but committed-head evidence is **unmet**. Published runtime/platform rows below are blocked or not run. Remaining engineering concerns are listed above separately from release/infrastructure blockers. A usable draft PR handoff and its draft status are **unmet** until the PR is opened and linked.

**Release/infrastructure blockers.** Public non-draft, non-prerelease aw v0.3.0 with both verified archives and public components, reviewed pins, real Docker and hypervisor hosts (Linux x86_64 and aarch64), and macOS arm64 Apple Containers/hypervisor host are needed. None was available for these runs; do not infer access from a host name or grant. No real aw was run. The draft image and PR template gate intentionally fail closed pending pins.

#### Release-input inventory

All values below are missing in `templates/Dockerfile.aw`; tests' synthetic hashes are not release inputs. Archive URL pattern: `https://github.com/prettysmartdev/aw/releases/download/v0.3.0/<asset>`; verify public release metadata, provenance, contents and SHA-256 independently.

| Exact key | Expected asset or registry reference |
|---|---|
| `AW_SHA=UNPUBLISHED_X86_64_SHA256` | `aw-0.3.0-x86_64-unknown-linux-musl.tar.gz` |
| `AW_SHA=UNPUBLISHED_AARCH64_SHA256` | `aw-0.3.0-aarch64-unknown-linux-musl.tar.gz` |
| `PIN_driver_default`, `PIN_input_stdin`, `PIN_context_basic`, `PIN_gate_ask`, `PIN_output_cli` | `ghcr.io/prettysmartdev/aw-{driver-default,input-stdin,context-basic,gate-ask,output-cli}:0.3.0` |
| `PIN_model_anthropic`, `PIN_model_openai`, `PIN_tools_fs`, `PIN_context_system` | `ghcr.io/prettysmartdev/aw-{model-anthropic,model-openai,tools-fs,context-system}:0.3.0` |
| `PIN_tools_manifest`, `PIN_tools_shell`, `PIN_skills` | `ghcr.io/prettysmartdev/aw-{tools-manifest,tools-shell,skills}:0.3.0` |

Each shorthand `aw:<name>@0.3.0` maps to the corresponding registry reference above. The Dockerfile generates temporary `model-anthropic.toml`/`model-anthropic.lock` and `model-openai.toml`/`model-openai.lock`: common components appear in both; each model in its own. Each generated lock entry needs reviewed `version = 1`, `hook`, `source`, `sha256`; the matching manifest hook `sha256` must agree. Compare release catalogue and [`crates/aw-data/src/defaults.rs`](https://github.com/prettysmartdev/aw/blob/865cf6d931f9a43afaf596b4e7cff790016e0c81980512c5772d9329229ddce4/crates/aw-data/src/defaults.rs), init and manifest/lock behavior at the published source, and use released aw **in a disposable container**, with no keys, to construct/review locks using `aw update -m` against each preparation manifest. Confirm `aw check` uses reviewed digest-resolved components. Replace all `UNPUBLISHED_*_SHA256` markers only with independently verified values; reconcile lock format and complete catalogue. Remove the Dockerfile `DRAFT:` marker only after both architecture builds and offline warm-cache, no-key preparation, guest ownership and no baked manifest/trust/secrets checks pass. Remove any development-only fixture overrides from the shipping path. Rebuild caches for each architecture and engine version. Never retain credentials in image layers or evidence.

#### Evidence ledger

The following sanitized summary is durable; earlier raw logs are in `/awman/context/workflow/` and may disappear. All Pass A runs used Linux 6.12.111 aarch64 microVM, base `c148bcadaec04cb42fb767009180e9ed515225ab` plus an uncommitted changing tree, `AWMAN_TEST_HOST_RESOURCES` unset, and no real image digest. P6's earlier tree fingerprint `a70358be65e573b81cd257d5af89edbfa234a50468eeff512d5bda0b737fa44c` predates later changes; it is not the final tree. Preserve sanitized CI logs/artifact URLs at the final commit rather than relying on this temporary directory.

| Behavior / suite | aw identity; image | Host/runtime; command and resources | Result and evidence / remedy |
|---|---|---|---|
| Local lint/unit `make check` | fake or n/a; none | Linux arm64, none; `make check`, no grants | PASS final working tree; `functional-final-check.log` |
| Local gate `make test` | fake; none | Linux arm64, fake runtime; `make test`, no grants | PASS 4,174 tests; `functional-test.log`; rerun at committed head |
| Gate and matrix registration | n/a; none | Linux arm64; `cargo xtask gates check` and `cargo xtask matrix check`, no grants | PASS, zero gate gaps; `functional-gates.log`, `functional-matrix.log` |
| Boundary/guest targets compile | n/a; none | Linux arm64; `make payloads` then `cargo clippy --locked -p awman-cli --test guest --test boundary --features builtin-runtime,guest-drivers -- -D warnings` | PASS at P6 tree; `p6-evidence/clippy-runtime-targets.log`; repeat on final head |
| `boundary-templates` both architecture tests | published required; none | Linux x86_64 and arm64 Docker; command and grant below | arm64 BLOCKED `aw-release-pins` (`p6-evidence/boundary-templates-aw.log`); x86_64 NOT RUN; supply release pins and hosts |
| `boundary-aw-docker` | published required; none | Linux x86_64 and arm64 Docker; command/grant below | BLOCKED `aw-release-pins`; `p6-evidence/boundary-aw-docker.log`; supply pins and Docker |
| `boundary-aw-apple` | published required; none | macOS arm64 Apple Containers; command/grant below | BLOCKED `aw-release-pins`; `p6-evidence/boundary-aw-apple.log`; supply pins and host |
| `guest-aw` | published required; none | Linux x86_64/arm64 and macOS arm64 builtin, hypervisor plus host store; command/grants below | BLOCKED `aw-release-pins`; `p6-evidence/guest-aw.log`; supply pins, host, payload and fixtures |
| `guest-strategy` aw cases | fake; none | same guest hosts, hypervisor; command/grant below | BLOCKED `hypervisor`; `p6-evidence/guest-strategy-aw.log`; supply hypervisor/fixtures |
| Development journey | source-built aw `865cf6d931f9a43afaf596b4e7cff790016e0c81980512c5772d9329229ddce4`; no image | Linux container; no run | NOT RUN: aw and components were built, but execution was denied and not retried; scripted model alone was exercised. This cannot qualify a published release |
| Published journey | published v0.3.0; digest unavailable | all supported hosts | NOT RUN; no published release inputs, digest or evidence. Never attribute fake/source-built results to it |

`make check` and `make test` succeeded again after audit fixes. Shellcheck was absent (the repository fallback was used); Windows, real Docker, Apple and guest execution were not performed. Earlier intermediate failures in P3/P4/P5 notes were superseded by the final hermetic runs, not by runtime evidence.

#### Reproduction and final gates

Run from the repository root on the final committed candidate. Use the toolchain in `rust-toolchain.toml`, `cargo-nextest` and Docker/Apple service appropriate to each host. Fetch pinned fixtures and payloads; do not use developer HOME, provider keys or host aw. Set `AWMAN_TEST_EVIDENCE_DIR` to a private writable directory, retain sanitized logs and the report with source SHA, release identity, image digest, host and actual grants. Check `ci/gates.toml` and `aspec/devops/testing.md` for prerequisites. The scripted model/launcher are committed at `tests/fixtures/aw/journey/`; released aw and components come solely from the reviewed image pins. Network is needed for acquisition/build, while warm-cache checks must block registry access.

```sh
cargo xtask fixtures fetch --tier guest
make payloads
cargo clippy --locked -p awman-cli --test guest --test boundary --features builtin-runtime,guest-drivers -- -D warnings
```

On **each** Linux x86_64 and Linux aarch64 host, set the actual authorized Docker endpoint; the example is only valid if that socket exists and is granted:

```sh
export AWMAN_TEST_HOST_RESOURCES='docker=unix:///var/run/docker.sock'
cargo xtask test run --suite boundary-templates
cargo xtask test run --suite boundary-aw-docker
export AWMAN_TEST_HOST_RESOURCES='docker=unix:///var/run/docker.sock,hypervisor'
cargo xtask test run --suite guest-aw
cargo xtask test run --suite guest-strategy
make validate-native
```

On a **macOS arm64** host with Apple Containers service and hypervisor granted:

```sh
export AWMAN_TEST_HOST_RESOURCES='apple-containers'
cargo xtask test run --suite boundary-aw-apple
export AWMAN_TEST_HOST_RESOURCES='apple-containers,hypervisor'
cargo xtask test run --suite guest-aw
cargo xtask test run --suite guest-strategy
make validate-native
```

The registered guest suites select the guest target/features; a focused diagnostic alternative is `cargo nextest run --locked -p awman-cli --test guest --features builtin-runtime,guest-drivers -E 'test(/^aw::/)'`, or `-E 'test(/^strategy::aw_/)'` for the two fake-aw strategy cases. Run the complete registered suites above for acceptance. `make validate-native` is broader than these focused suites and may require additional registered resources; missing ones are BLOCKED, never a pass. Retain each host's evidence, including both template architectures and image digests.

At the final candidate, after refreshing main and fixing drift, run:

```sh
unset AWMAN_TEST_HOST_RESOURCES
make check
make test
cargo xtask gates check
cargo xtask matrix check
git diff --check
```

Run the applicable manifest gates, parity, architecture and security checks described in `ci/gates.toml` and `aspec/devops/testing.md`; rerun every runtime suite affected by changes to source, pins, image or fixtures. The `pr` gate includes `boundary-templates` and remains blocked until real pins and Docker are available. Record failures and missing grants separately from passes.

#### Release contract and selected designs

Compare the published tag and relevant newer main changes to the reviewed aw SHA, without treating unreleased main as the release contract: selector/argv precedence and component-owned flags; root OSC 7501 app/clear, split records and suppression; secret-free check/update; complete defaults/init catalogue and digest locks; session schema and conversation header; exact-ID recorded-manifest resume; renamed gate and hook-state layouts; `{add-dir}` grants; and fork creation/discard behavior. Verify loader trust record format and widening classification against actual release. See upstream source links in this work item and fixtures under `tests/fixtures/aw/`.

**Trust binding (D1):** a bounded no-follow snapshot supplies review, awman approval and a seeded aw trust record; a private read-only carrier and `AW_MANIFEST` select aw's unchosen-manifest loader route, never forwarded `-m`. The loader compares what it reads to the reviewed record before hooks; a final recheck can veto but is not the binding. aw's non-widening classifier is an explicit limit, not unconditional byte equality during execution. This differs from the issue's explicit `-m` wording and must be called out in the PR. Anchors: `tests/component/command/aw_manifest.rs`, `tests/component/data/` aw manifest tests, `ci/acceptance-matrix.toml`, and the reviewed-workspace journey in `tests/boundary/support/aw_journey.rs`; author the missing real-loader replacement-race regression and confirm real loader behavior in Pass B. Cache overlays/`--cache-dir` and trust-store overlay aliases are refused. Workspace programs in process grants and skill text are not hashed.

**Profile sanitizer (D2):** retain only validated canonical UUID session records reserialized with `manifest.chosen=false`, redacted conversation and valid blobs; retain no hook state, trust, executable configuration or permissive grants. Drop recognized qualified state; refuse an individual session when unknown restrictive state cannot safely be dropped. Inspect descriptor-relatively with bounded metadata, stream large content, validate the output allowlist, purge stopped runs and preserve prior generation on failed export. Deliver fresh reviewed host settings next to retained history; resume the exact recorded manifest without task replay or fallback. Anchors: `tests/component/command/settings_profiles.rs`, `tests/component/command/native_resume.rs`, `tests/component/data/agent_profiles.rs`, `tests/fixtures/aw/sessions/`, and `ci/acceptance-matrix.toml`; real fresh-container re-prompt remains unproven. `aw_manifest::only_aws_own_plugin_skills_hook_qualifies`, `aw_manifest::compiled_code_and_trust_carrier_have_no_guest_alias`, `aw_manifest::approval_stores_cannot_be_mounted_into_an_agent`, and `settings_profiles::aw_refuses_one_session_and_purges_the_rest_of_a_stopped_run` anchor audit fixes.

#### Ordered Pass B checklist

1. Resume the **existing draft PR**; verify public v0.3.0 release, immutable source, both musl archives, checksums and public components; record URLs and independently verified digests. If any are unavailable, retain draft and name the missing input.
2. Close the missing real-loader replacement-race test gap, then compare the published contract and newer main against the reviewed SHA and assumptions above; update specs, fixtures, code and docs for actual release differences and record them.
3. Complete the inventory and remove draft markers/overrides; build both architecture images, verify ownership, no secrets/default manifest/trust, no-key preparation and registry-blocked warm cache; retain image identities and logs.
4. Run each listed published-binary Docker, Apple and builtin guest suite on its named host, plus fake strategy cases. Verify interactive/one-shot, approval, shell, extra directories, read-only, trust changes, cancellation and fresh exact resume with current settings and no retained always-grant. Pinger tests remain fake.
5. Refresh against current awman main, address review findings, run final gates and all affected runtime suites on the final candidate; tie evidence to exact commit and image bytes.
6. Update this item and PR with release identity, pins, changes, evidence and remaining blockers. Check every final acceptance item. Mark the PR ready only when all required evidence passes; otherwise keep it draft with the recovery action. Do not merge, auto-merge, close #179 early or run an awman release.


### Pass B — final qualification after aw v0.3.0 is publicly released

The follow-on agent resumes the existing draft PR and work item; do not reimplement the integration or open a competing PR.

- [ ] **Establish the publication prerequisite.** Verify a public, non-draft, non-prerelease v0.3.0 release with its immutable source commit, both Linux musl archives, checksum data and required publicly retrievable components. Verify downloads without relying on private account/registry access. A tag, development version string, release announcement, partially uploaded release or private component alone is insufficient. Record URLs, source SHA and verified digests. If incomplete, keep the PR draft and report the exact missing input; do not substitute v0.2.0 or an arbitrary newer release.
- [ ] **Refresh the contract.** Compare the published tag to Agent A's recorded aw baseline and inspect relevant newer main changes for drift. Verify the assumptions listed in the handoff, especially gate/session persistence and flags. The published source/assets define qualification; do not silently implement an unreleased main-only contract. Update specs, fixtures, code and docs for real differences and record them.
- [ ] **Finish pins and images.** Replace all missing/draft-only pins with verified per-architecture archive checksums and reviewed component digests/complete locks. Remove development-only overrides from the shipping path. Build both Linux architectures, verify UID/home/cache ownership, no secrets/trust/default manifest, no-key preparation and registry-blocked warm-cache execution. Retain image identities and logs.
- [ ] **Run published-binary qualification.** Execute the prepared Docker, Apple Containers and builtin guest suites on the supported Linux/macOS hosts. Confirm the acceptance journeys, fresh-container exact resume with fresh host settings and no retained “always” grant, read-only behavior, manifest/trust failures, blocking/cancellation and owned-resource cleanup. Pinger regressions continue to use fakes; this task adds no real-host-agent test exception.
- [ ] **Refresh and check the PR.** Bring the draft branch up to current awman main, resolve drift and address review findings. Run the applicable manifest gates, parity/architecture/security checks, `make check`, `make test`, `cargo xtask gates check` and `cargo xtask matrix check` at the final candidate. Rerun affected runtime evidence after relevant input changes; earlier evidence must not be attributed to changed bytes.
- [ ] **Report final readiness.** Update the work item/PR with published release identity, pins, changes since handoff, final-head evidence and all remaining blockers. Review the original acceptance criteria below against actual results. Mark the PR ready for review only when all required evidence is passing and no blocker remains; otherwise keep it draft with a precise recovery action. Do not auto-merge, close the issue early or run an awman release as part of this handoff.

**Final exit:** published v0.3.0 is verified, all original acceptance criteria have evidence, required gates pass and the PR is ready for maintainer review/merge. Lack of a host or a changed upstream contract remains visible work, never a passing skip.

## Edge cases and test considerations

Use `awman-test-support`, private state, owned fakes/processes, deadlines and typed capabilities. Extend existing suites at the lowest useful tier; counts and one-test-per-permutation are not goals.

| Tier | Required behavior/failure boundary |
|---|---|
| Unit | Selector precedence and argv forms; env reference recognition; encoded prompt bounds; mode conflicts; adapter capabilities; exact UUID and bounded metadata validation; trust-key migration; deterministic dependency identities and profile selection. No subprocesses. |
| Component | All launch routes refuse missing/untrusted setup before agent start; actual branch/PR worktree; changed/missing/created lock, local component, plugin executable bit and process config; review cancellation and replacement races; duplicate selectors and overlay masking; host ping selector poisoning and `--prepare-only`; settings precedence/exclusions/budgets; renamed gate state removed; unknown restrictive state refusal; large transcript/blob with small metadata; fresh settings plus retained history; profile locks and failed cleanup; stdout/stderr/exit forwarding; workflow/automation status and cancellation; custom `aw` collision warning. |
| Boundary | `tests/boundary/templates` and appropriate Docker/Apple suites with explicit grants: architecture-specific template build, released CLI flags, no-key `check`/`update`, complete warm cache with registry access blocked, no baked manifest/secrets, real PTY/one-shot journeys and resource cleanup. |
| Guest / native diagnostic | Real builtin launches, correct UID/home/cache, mounts and network policy, interactive/headless/resume behavior on supported Linux/macOS hosts. Run through registered guest/native-diagnostic workflows; do not add provider behavior to unrelated release checks. |

Extend relevant existing contracts in `tests/component/data/agent_catalogue.rs`, parity agent tables, `native_plan.rs`, `native_resume.rs`, `automation_admission.rs`, `automation_observers.rs`, `settings_profiles.rs`, `skill_overlays.rs`, `engine/host_settings.rs`, profile data tests and container argv adapter tests. Update `cargo xtask gates check` / matrix validation inputs when suite registrations change. No minimum-version refusal tests: instead assert `cli_version=None`, user version ownership and unmodified upstream flag failures.

## Documentation and compatibility

- `docs/03-agent-sessions.md`: setup first (`aw init`, opt-in file/manifest tools, explicit shell/skills setup, `env()`), native chat, strict modes, manifest approval, copies/path mapping, extra directories, cache/network, resume, fork limits and troubleshooting.
- `docs/04-security-and-isolation.md` and `docs/15-custom-agents.md`: manifest trust, pinger restrictions, reserved-name migration, sanitized profiles and no remembered “always” approvals across retained runs.
- Audit agent/capability lists in `docs/05*`, `06*`, `07*`, `08*`, `11-runtimes.md`, `14*`, `15*`, CLI help and release notes. Replace “all eight built-ins support --plan” claims. Explain text-only API output and best-effort terminal automation.
- Existing custom definitions named `aw` become shadowed by the built-in; keep the existing discovery warning and tell users to rename the definition and references before upgrading. Do not overwrite their files.
- Keep implementation decisions in the work item/aspec and code comments. Published docs describe current user behavior, not “WI 0179 implementation.”
- Rollback is a code/template revert before publication, or a corrective release after publication. Do not rewrite host manifests or delete profiles/trust records to roll back. New trust/layout versions must fail safely in older readers; preserve unknown state for recovery. No awman release is performed by this planning task.

## Acceptance criteria — final merge, after Pass B

- [ ] A user with supported host setup and explicit key overlay opens native aw chat, sends a seed/follow-up, receives approvals, and completes a one-shot file-edit task. With the shell hook, a command runs. Host setup is unchanged.
- [ ] Missing setup, unsafe paths, unsupported mode/capability and unapproved/changed repository executable inputs produce clear failures on all routes; no first-run setup or unintended host invocation occurs.
- [ ] File-enabled init manifests can use authorized additional repositories/context; absent `{add-dir}` fails visibly. Skills work when explicitly configured; no hook/grant is invented.
- [ ] Workflows distinguish done, blocked, failure and cancellation; best-effort automation is truthful, full/structured headless automation remains refused.
- [ ] An exact qualified session resumes in a fresh container with a fresh validated manifest, retained conversation, no task replay and no retained permissive approval. Missing fork/custom-state limitations are explicit.
- [ ] Both Linux image architectures and supported Docker/Apple/builtin routes have the required recorded evidence; v0.3.0 assets/components exist and match the shipped pins.
- [ ] User docs, spec, catalogue/parity checks and custom-name migration are complete.

## Remaining risks / merge blockers

The Pass A handoff record above supersedes the preparation-stage status descriptions below; completed implementations and outstanding engineering gaps are identified there.

1. **Upstream publication (Pass B):** v0.3.0 archives, checksums, component pins and release-tag verification are outstanding; main implementation is not a published release. This blocks qualification/merge, not Pass A implementation or opening a draft PR.
2. **Reviewed-input binding (Pass A):** P2 must prove that approval binds the bytes executed while preserving writable repository-manifest behavior. A check-then-reopen implementation does not satisfy this requirement. **Design resolved in P0 (D1); implementation and regression proof remain P2 work.**
3. **Profile qualification (both passes):** P5 must implement and prove safe retention/refusal against reviewed-source fixtures in Pass A; Pass B requalifies the released baseline and real resume. Native aw session persistence is broader than awman's permitted profile persistence. **Design resolved in P0 (D2); implementation remains P5 work.**
4. **Host-ping isolation (Pass A):** validated executable plus empty cwd does not neutralize aw's environment/config dependencies. P2's constrained existing-pinger path must be demonstrated before enabling the ping. **Policy frozen in P0 (contract record); implementation remains P2 work.**
5. **Runtime/platform evidence (both passes):** none was run for this preparation. Pass A implements the complete P6 harness and runs available checks; Pass B supplies published-binary and remaining platform evidence. Unavailable infrastructure must remain visible as blocked.

## Out of scope

- Implementing an adapter for `aw -s`, ACP or the future event log in this issue.
- Supplying/merging an awman agent manifest or waiting for `extends`.
- Automatically passing manifest-named secrets, discovering arbitrary relocated host homes, or copying host compiled caches.
- Retaining executable manifests/plugins or permissive gate state in settings profiles.
- Adding agent version admission, new host-agent triggers, a runtime backend or a release workflow.


## Fixtures and acceptance-matrix anchors

Synthetic fixtures live in `tests/fixtures/aw/` (index and rules in its
`README.md`): manifests with sibling locks (including a decoy lock, a missing
lock and an unpinned local component), process-hook config files (first-grant
relative, absolute through a `guest` path, escaping), a plugin tree with an
executable bit and its tree digest, secret-reference shapes, host-home layouts,
session records (valid, renamed gate, unqualified hook state, discarded fork,
malformed and hostile records, a large-transcript recipe), gate-ask
`always-by-origin` state, OSC 7501 streams (app-less `7501;state=clear`, split
records, suppression precedence) and aw error reports (AW0114, AW0162, AW0152,
AW0500, AW0509). They are based on upstream source, not on a run of aw.

Existing suites the work extends (`ci/gates.toml`): `component-command`,
`component-profile-commands` (`command::settings_profiles::`,
`command::native_resume::`), the component data/engine/security/parity suites,
`boundary-templates` (`templates::`), the Docker/Apple boundary suites and the
builtin guest suites. P6 registers `boundary-aw-docker`,
`boundary-aw-apple` and `guest-aw` (shared steps:
`tests/boundary/support/aw_journey.rs`) and adds `ci/acceptance-matrix.toml`
cells for the anchors named in D1 and D2 plus:
`aw-argv-contract`, `aw-mode-strict-refusals`, `aw-missing-setup-all-routes`,
`aw-secret-name-diagnostics`, `aw-host-ping-selector-poisoning`,
`aw-host-ping-prepare-only`, `aw-settings-home-layouts`, `aw-settings-budget-exclusions`,
`aw-add-dir-awman-once`, `aw-osc-replay`, `aw-automation-require-full-refused`,
`aw-workflow-blocked-never-advances`, `aw-template-pin-fail-closed`,
`aw-template-no-baked-setup`, `aw-custom-name-collision`.

## Codebase integration

- Follow the layer contract: selection grammar, manifest shape, inventory,
  digests, session metadata and trust-store types in Layer 0 (`src/data/`);
  bounded readers in `src/data/fs/`; admission, delivery, settings, pinger policy
  and the profile sanitizer in Layer 1 (`src/engine/`); the one review/approval
  flow and route call sites in Layer 2 (`src/command/`); frontends only implement
  the review trait. Engines never prompt or grant approval.
- One definition drives every consumer: no aw-specific branch in frontends, no
  screen matching, no second option model.
- Per-step file ownership for this workflow is recorded in the workflow notes
  (`file-ownership.md`).
- Tests follow `aspec/devops/testing.md` and `ci/gates.toml`; use
  `awman-test-support`; missing infrastructure is blocked evidence.
