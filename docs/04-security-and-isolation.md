# Security & Isolation

awman is built around a simple principle: agents never run on your host machine. Every agent session runs inside an isolated environment — a container or microVM — that only sees what you explicitly give it. This section explains the isolation mechanisms and when to opt into elevated access.

---

## The containment model

The daemon's owner-only local socket or named pipe authenticates its local
owner using operating-system identity. Network listeners use TLS and named API
keys. An API key is a separate caller identity and does not grant owner-only
access to configuration or other local management operations. Requests with
browser-origin headers on a network listener are refused; an `Origin` header
never grants access.

By default, an agent environment:

- Sees only your current Git repository (mounted via bind mount or virtiofs)
- Receives your credentials through a secure per-session channel (never exposed to other sessions)
- Has no access to your home directory, SSH keys, or host Docker daemon
- Is stopped or removed when the session ends

This means a misbehaving agent can't access your SSH keys, can't run arbitrary containers on your behalf, and can't touch files outside the project. The worst case is that it makes bad edits inside the repo — which git can undo.

**Docker / Apple Containers:** agents run in a Linux container or lightweight VM respectively. The container is removed (`--rm`) when the session ends. Most agents receive credentials as environment variables. Claude Code is the exception: it receives a live-updated credential file (access token, expiry, and scopes only — never the refresh token) written into its staged settings directory and kept fresh for as long as the session runs. See [Live credential refresh](#live-credential-refresh) below.

**Builtin microVM (`builtin`, macOS on Apple Silicon and Linux x86_64 with KVM):** agents run in a per-session microVM whose hypervisor, kernel, and guest agent are embedded in the awman executable. The builtin runtime does not use a host runtime helper to start or manage VMs; the separate `docker` or `container` CLI is used only for an explicitly enabled, source-matched image build during `awman ready` or when a launch finds its agent image missing. That build uses the configured local image source and repository Dockerfiles/build context; it does not move agent execution out of the microVM. Environment overrides that could replace the builtin runtime are rejected; the error identifies the variable to unset. The VM is started by a separate awman process running the same executable, which is what holds the hypervisor access (`/dev/kvm` access on Linux, or the `com.apple.security.hypervisor` entitlement carried by awman's ad-hoc code signature on macOS); the internal `awman machine` entry point that process uses is reserved and not a public command. Sessions are removed when they end, and if the awman process that launched a session exits, the session's VM stops with it. Its private state directory must be owned by you (mode `0700`, no symlinks). Every mount into a session, including any overlay, is checked before creation and refused if it isn't a regular file or a directory — a Unix socket (such as the Docker socket), FIFO, or device node can never be bridged into the guest that way. Images are imported only from a source you configure, verified against their digests, and rejected if their layers contain path traversal, writes through symlinks, device nodes, or unsafe hard links; awman never runs Docker credential helpers, and registry credentials go only to the registry itself. Claude credentials use the same staged, refresh-token-free, mode-`0600` file as the container runtimes, delivered as a single-file mount. Agents run as the image's non-root user, which reads that file inside the guest, and a live credential refresh reaches every running session atomically.

Guest network policy is configured through `runtime.builtin.network`; the repo may only narrow the global ceiling. The policy is resolved per launch from the repo the session runs in: the repo block narrows the policy for every launch in that repo (TUI, API and squad sessions, and workflow worktrees, which keep the narrowing of the checkout you launched from even before you commit it), and no launch can widen the global ceiling. Every session reads the global ceiling from the same global config the awman process loaded, including one relocated with `AWMAN_CONFIG_HOME`. The host-side network stack enforces it without TLS interception or ambient proxies: allowlisted HTTPS is permitted only for an allowed, DNS-bound server name, hostname rules deny UDP/QUIC, and `none` gives the guest no network device. These rules are tested in real guests; see [Runtimes: Network](11-runtimes.md#network) for exactly what is and isn't inspected (encrypted HTTP `Host` and ECH inner names are not).

See [Runtimes](11-runtimes.md#builtin-microvm-experimental).

### Terminal output and host terminal variables

When agent output is attached to a host terminal, awman filters terminal
control sequences before writing it to the host. Printable text, ordinary
cursor and colour controls (CSI), standard escape sequences, and OSC titles,
hyperlinks, and icon names (OSC 0, 1, 2, and 8) pass through. Other OSC
sequences are removed, including clipboard access (OSC 52), file transfer,
palette changes, and terminal notifications (OSC 9, 99, and 777). OSC 7501
program-status reports are removed or parsed and re-encoded from sanitised
fields; raw reports and terminal queries are never passed through. DCS, SOS,
PM, and APC strings are removed in full, including Kitty graphics. tmux
passthrough wrappers are removed and their contents are scanned again by the
same filter. Incomplete control strings are dropped at detach. This
filter applies to TTY attach output; the TUI's in-process terminal display is
separate.

Containers do not receive these host-terminal variables, even when an overlay
asks to pass one through: `REX_*`, `TMUX`, `TMUX_*`, `ZELLIJ`, `ZELLIJ_*`,
`STY`, `WINDOW`, `TERM_PROGRAM`, `TERM_PROGRAM_VERSION`, `TERM_SESSION_ID`,
`WEZTERM_*`, `KITTY_*`, `ITERM_*`, `LC_TERMINAL*`, `ALACRITTY_*`, `GHOSTTY_*`,
`VTE_VERSION`, `WT_SESSION`, and `WT_PROFILE_ID`. awman warns when it removes
requested variables. Inside every container, `TERM` is `xterm-256color`;
`COLORTERM` is `truecolor` only when the host had `COLORTERM` set. If an agent
needs one of the blocked values, copy it into a differently named host
variable before launching awman, then pass that new variable with an `env()`
overlay.

### Live credential refresh

Claude Code's OAuth refresh token — the credential that could mint new access tokens indefinitely — never leaves your host and is never given to a container. Instead, for each session awman writes a sanitized, awman-authored `.credentials.json` (access token, expiry, and scopes only, mode `0600`) into the staged `~/.claude` directory that's bind-mounted into the container; the host's own `~/.claude/.credentials.json` is excluded from that mount entirely.

While a Claude session is running, awman's credential-refresh monitor watches the access token's expiry. Shortly before it would expire, the monitor triggers a host-side refresh: it invokes the same sanctioned, hardcoded ready-check ping that `awman ready` uses to verify your local agent is authenticated (fixed prompt, no user input, no repository content, an empty private working directory; see [The host agent check](#the-host-agent-check)) — this causes your host's Claude Code installation to rotate its own Keychain entry. The monitor then atomically replaces the staged credential file for every live session with the new token, so a long-running container observes it on its next request without a restart.

A workflow step whose credential is close to expiry asks for a refresh before it starts. A dynamic or Squad leader with a near-expiry credential waits for its live session's first monitor check. Both wait up to 30 seconds and check the staged file before sending work. A still-valid token can be used with a warning. An expired token stops the launch. A chat, prompt, audit or authoring helper starts with the current token.

If a workflow step exits with a recognized authentication error, awman can request a refresh even if the token has time left. It retries once when a replacement is available. A leader can retry once if its credential has already changed and it exited before producing a workflow or verdict.

If the host can't refresh (asleep, logged out, offline), awman keeps the last-known-good token in place, warns loudly, and retries with backoff; it never leaves a container with no credential at all. This behavior is on by default and can be tuned or disabled — see [Control credential refresh](07-configuration.md#control-credential-refresh-agentsauthrefresh).

Every runtime command awman runs is printed before it executes; see [Command transparency](#command-transparency).


### Mount authority

An agent's workspace mount is bounded by an *authority* that awman decides before any container or microVM exists, and a launch can never exceed it:

- **CLI and TUI.** The authority is the directory you ran awman in, or the Git repository root that contains it. If you start below the Git root, awman asks whether to mount the root or only the current directory, and it never mounts anything above the Git root. If you choose to mount only the current directory, the authority narrows to that directory and includes no Git directory, so the launch mounts neither the rest of the repository nor its `.git`. Non-interactive runs (piped or `--headless`) do not ask: they mount the Git root, as described under "Starting in a subdirectory" in [Agent Sessions](03-agent-sessions.md#freeform-chat).
- **API sessions.** A `workDirs.allow` entry authorizes exactly that directory. It must be its own Git root (a real `.git` directory), or a plain directory that is not inside any repository. A subdirectory of a checkout, a linked worktree, or a directory whose `.git` is a file or symbolic link is refused with HTTP 403 `forbidden_workdir`, naming the enclosing repository you would have to allow explicitly. A direct child of a `workDirs.roots` directory is also refused if its Git configuration redirects the work tree (`core.worktree`). Remote clones live under the API root that awman owns.
- **Every launch is re-checked.** Immediately before each container or VM is created, including retries and recovery, awman confirms again that the workspace is the authorized directory and that any Git metadata mount belongs to that same repository. If the directory was replaced (for example by a symbolic link) after approval, or a launch would mount Git data from another repository, it is refused before anything starts with an error such as `refusing to launch: the mount … is outside this session's authorized workdir`.
- **After a restart.** Saved sessions are checked again against the current allowlist. A session created by an older awman, moved, or no longer allowlisted stays visible, but commands against it are refused with HTTP 409 `mount_authority_revalidation_required`; close it and create a new session under the current policy.

Settings, overlay, context, prompt and skill mounts keep their own boundaries described elsewhere in this guide.

### The host agent check

The one place awman runs an agent program on your host is the readiness and credential-refresh ping. It runs only for four reasons: `awman ready` with the full checks (not `--prepare-only`, which reports authentication as `not_checked` and never pings); the credential-refresh monitor keeping a live session's token fresh; a workflow step about to start with a credential close to expiry; and, at most once per step, recovery after a step fails with an authentication error the agent recognizes. It sends a fixed greeting only: no task, no repository content, and an empty private working directory.

awman chooses the program conservatively. Only absolute entries of your `PATH` are considered, each is resolved to its real location, and anything that resolves inside the current repository, the working directory or a linked worktree of the repository (including a symbolic link pointing there) is refused; later `PATH` entries are tried. The program that was checked is the program that runs. There is no fallback to a bare name or a relative path. Results are reported truthfully: a missing agent is `not installed`, a refused one is `refused: resolves inside the checkout`, and neither counts as authenticated or blocks container work. A refresh with no session context to resolve against does not run anything and reports a stale refresh. For [aw](03-agent-sessions.md#aw-agent-wasm), which has no login to refresh, only `awman ready` runs the check. An empty directory is not enough to keep aw away from repository settings, so awman also removes variables that would select a manifest, component or state location (`AW_MANIFEST`, `AW_HOME`, `AW_DEV_COMPONENTS`, `XDG_*_HOME` and related). It runs the check only when your default manifest and everything it loads are outside the repository, use no plugins and grant no programs or extra file access; otherwise it runs nothing and `ready` shows the check as skipped, with the reason. Custom agents that declare `[ping]` follow their own approval rule (see [The optional host check](15-custom-agents.md#the-optional-host-check-ping)).

### Private files

awman's own state (the data directory and files holding credentials, profiles and databases) must be private to you. New directories and secret files are created owner-only (`0700`/`0600`). An existing one that is too open, owned by someone else, a hard link, or reached through a symbolic link is refused rather than repaired. On Windows, awman checks the directory's access list instead of Unix modes: the data directory (including one set with `AWMAN_HOME`) must be owned by you and may grant access only to you, SYSTEM and Administrators; a broader directory, a hard link, a junction or reparse point, or a network (UNC) path is refused with `invalid path <path>: <reason>; remove it and retry`. awman creates new private Windows directories with an owner-only access list but never changes the access list of one that already exists; choose a private location (for example under your profile) or remove the offending item. Platforms or filesystems that cannot provide these checks are not covered by the guarantee.
---

## Custom agent definitions

[Custom agents](15-custom-agents.md) are defined by TOML files, so awman treats them as untrusted input until you approve them:

- **Approval per content hash.** Definitions in a repo's `.awman/agents/` must be approved before awman builds or launches them. The approval covers the TOML and any Dockerfile it references, and is stored in `~/.awman/trusted-agents.json`; changing either file asks again. Global definitions in `~/.awman/agents/` are your own and need no approval unless they declare `[ping]`. Unattended callers (`-n`, `--json`, the API, the squad daemon) never prompt and fail instead — see [The approval prompt](15-custom-agents.md#the-approval-prompt).
- **Containers only.** Agents run in the same containers and microVMs as built-in agents. The one host-side command a definition can request is the optional `[ping]` check during `awman ready`; it is shown in the approval prompt, runs only after you approve (the approval covers the exact definition and the resolved program path, and is asked again if either changes), from an empty temporary directory, with an awman-chosen greeting as the last argument. Without `[ping]`, `ready` skips the host check. See [The optional host check](15-custom-agents.md#the-optional-host-check-ping).
- **No shell.** Commands are argv arrays and install steps are written into the image build in a form that cannot run outside their own `RUN` step.
- **Host-path deny-list.** A definition cannot mount `.ssh`, `.gnupg`, `.aws`, `.azure`, `.config/gcloud`, `.kube`, `.docker`, `.awman`, `.netrc`, `.git-credentials`, `.config/gh`, `.password-store`, `.local/share/keyrings` or `Library/Keychains` — or any directory above, inside, or symlinked onto them — as its settings directory. The same holds for awman's actual data directory and the real targets of these directories when they are themselves relocated by a symlink.
- **Your Dockerfile, your responsibility.** If you [take ownership](15-custom-agents.md#taking-ownership-of-a-rendered-dockerfile) of a rendered Dockerfile by removing its header line, awman builds it as written and no longer checks it against the approved definition.

---

## aw manifests

An [aw](03-agent-sessions.md#aw-agent-wasm) manifest chooses the code that runs with your model keys, so awman treats repository-controlled manifests like custom agent definitions:

- **Approval before launch.** A manifest, lock, local component, plugin or process configuration that lives where an agent can write to it needs your approval, even when you select it with `-m` or `AW_MANIFEST`. So does repository configuration that selects a manifest or adds aw flags, other than `--fork` and `--add-dir`. All repository-level `agents.flags.aw` entries are part of what you approve. A setup made only of files in your host aw home does not.
- **You are asked where you work.** `chat`, `exec prompt`, `exec workflow` and `awman ready --agent aw` all show the review when an approval is missing. It lists permissions and variable names first, then the manifest, and after the first approval only what changed.
- **The approval covers exact contents.** Any change asks again, including the creation of a file that was absent. Returning to one of the last eight versions you approved does not. The check is repeated for every workflow step and retry, in the worktree that runs.
- **Checked again right before the start.** awman compares the files with your approval once more before the container is created, and then starts aw with the path of exactly that manifest. Configuration files of native programs, such as a plugin's `mcp.json`, are read-only during the session.
- **No unattended approval.** `--yes`, `--yolo`, `--headless`, API, worker and Squad runs never approve: they fail and name the manifest. Declining stops the launch; awman does not switch to another manifest.
- **Separate store.** Approvals are in `~/.awman/trusted-aw-manifests.json`. They never count as custom agent approvals, and the reverse.

Once the session is running, aw's own approval rules apply to what the agent does. If the manifest changes and gives the agent more access, aw asks you in an interactive session and refuses the agent's request in a headless one.

**Kept forks.** When the agent saves a changed manifest with aw's `--fork`, awman keeps the new manifest and its lock in `~/.awman/aw-forks`, separately for each worktree. It never puts them in your host aw home. A kept fork runs only if you select it, needs your approval like a repository manifest, and is mounted read-only. See [Read-only workspaces, edits and forks](03-agent-sessions.md#read-only-workspaces-edits-and-forks).

**Profiles keep history only.** An aw [settings profile](03-agent-sessions.md#settings-profiles) retains validated conversation records. It never retains manifests, plugins, trust records, logs, caches or hook state, so earlier "always" approvals do not carry over to a resumed session. awman names the hooks whose state was dropped. A session with a damaged record is not offered for resume.

---

## Default agent images

awman publishes [default agent images](11-runtimes.md#default-agent-images) that you can use instead of building your own. An agent image runs next to your code and receives your credentials during a session, so treat its origin like that of any other program you install.

**What they contain.** Debian, common development tools and one agent, installed by the same template that awman uses for a local build. The agent runs as the user `awman`, not as root. There is no `sudo`, `awman` has no password, and the only setuid programs are the ones Debian ships. The image is published without a credential, token or key: a check searches its configuration and, in every layer, the folders that a build writes to, such as home folders, `/etc`, `/opt`, `/usr/local` and `/tmp`. It does not search Debian's own files, or the text of files over 1 MiB, such as the agent's program. You sign in to your agent yourself. As with a local build, awman passes credentials in when a session starts and never writes them into the image.

**How they are published.** GitHub-hosted runners build the images from awman's repository and test each platform before anything is tagged. Only the jobs that publish, tag and clean up can write to the packages, a pull request can never start those, and no stored registry password exists.

### Verifying a default image

Each image has two kinds of attestation, signed through GitHub:

- **Build provenance** names the workflow and the commit that the image was built from. It belongs to the digest of the image as a whole, the one you pin and the one a tag names.
- **A software bill of materials (SBOM)** in SPDX format lists the Debian packages and what the agent's installer added. Each platform has its own, attached to the per-platform digest.

Verify them with the [GitHub CLI](https://cli.github.com/), signed in to any GitHub account. For a release image, first look up the commit of the release's Git tag, then require exactly that commit:

```sh
git ls-remote https://github.com/prettysmartdev/awman "refs/tags/v0.16.0^{}"
gh attestation verify oci://ghcr.io/prettysmartdev/awman-codex:v0.16.0 --repo prettysmartdev/awman --signer-workflow prettysmartdev/awman/.github/workflows/images.yml --source-digest <commit>
```

For a nightly, require the main branch instead:

```sh
gh attestation verify oci://ghcr.io/prettysmartdev/awman-codex:nightly --repo prettysmartdev/awman --signer-workflow prettysmartdev/awman/.github/workflows/images.yml --source-ref refs/heads/main
```

You can use `@sha256:<digest>` in place of the tag to check exactly what you pinned. If verification fails, don't use the image.

To read the SBOM, use the digest of your platform, which `docker buildx imagetools inspect <image>` lists under `Manifests`. The digest of the whole image has no SBOM. For a release image:

```sh
gh attestation verify oci://ghcr.io/prettysmartdev/awman-codex@sha256:<platform digest> --repo prettysmartdev/awman --signer-workflow prettysmartdev/awman/.github/workflows/images.yml --source-digest <commit> --predicate-type https://spdx.dev/Document/v2.3 --format json --jq '.[0].verificationResult.statement.predicate' > sbom.json
```

An attestation proves where an image was built and from which source. It does not prove that the software inside has no vulnerabilities, and the agent itself comes from its vendor.

### Why pin a digest

A tag is a name that the registry can point at something else. awman never moves a `vX.Y.Z` tag, but the registry doesn't enforce that, and `nightly` moves by design. A digest is a hash of the image: if the content differs, the digest does too, and the pull fails instead of giving you something else. Pin the digest you verified, and change it when you decide to upgrade. A pinned image gets no security updates until you do.

---

## Worktree isolation

The `--worktree` flag on `exec workflow` runs agent sessions in an isolated Git worktree rather than your main working directory. `chat` and `exec prompt` can use worktrees too; see [Session worktrees](#session-worktrees). The agent's changes land on a separate branch, completely isolated from your current work until you decide what to do with them.

```sh
awman exec workflow path/to/workflow.toml --worktree
```

### Why use it

- The agent can make sweeping changes without your working branch becoming unstable mid-implementation
- You can review the full diff as a coherent unit before it touches your main tree
- If the output isn't useful, discard it with a single keypress — no `git reset` needed
- Works with `exec workflow`: all steps in the workflow share the same isolated worktree

### How it works

1. awman creates a branch from your current `HEAD`, named after the work: `awman/ENG-123-fix-login` for a work item (the identifier and title), `awman/plan` for a workflow file, or a plain word such as `awman/work-item`. You see the name, and can edit it, before anything is created; the prefix and separators are [configurable](07-configuration.md#branch-and-worktree-names)
2. A worktree is checked out under `~/.awman/worktrees/<repo-name>-<hash>/`, in a folder with the same readable name (`awman-ENG-123-fix-login`; a `/` in the branch becomes the part separator, never a nested folder). `<hash>` is 8 hex characters derived from the repository's full path, so two checkouts with the same folder name never share a worktree, and it is never part of the branch or folder name
3. The agent container mounts the worktree instead of your repo root, with the shared Git directory laid out so that [worktree linkage is protected](#git-in-agent-containers)
4. When the run ends, you choose what to do with the branch

Names are shortened at a word boundary when long. Values you type in the editor are used exactly as typed and refused if Git or the file system cannot accept them. A name that is already in use is never reused or overwritten: awman picks the next free numeric suffix. Resume and recreation use the branch and worktree the run recorded. Branches and worktrees from earlier naming schemes remain on disk and are not searched, migrated or resumed automatically; open them with `--branch` or `--worktree`, and see the [v0.14.0 upgrade notes](releases/v0.14.0.md#upgrade-notes).

### After the run

When a worktree run completes or is aborted, the worktree is kept on disk and awman asks what to do with it:

| Key | Action |
|-----|--------|
| `m` | Merge into the branch you started from, then pick a mode: `m` merge (no squash), `s` squash into one `Implement <branch>` commit, or `l` leave the branch alone |
| `d` | Discard — remove the worktree and delete the branch |
| `k` | Keep the worktree and branch for manual review |

An aborted run is never deleted automatically. If the merge fails, the worktree is kept and awman can launch a merge-fix agent. An interrupted run's worktree can be resumed or recreated (recreate deletes the branch and its commits). Dirty merge targets, merge failures and existing worktrees each have a flag to answer up front; see [Worktrees](05-workflows.md#worktrees) and [Worktree merge-back](05-workflows.md#worktree-merge-back).

A `checkout_create_branch` setup step is skipped with a warning in a worktree run, since the run already has its own branch.

### Submodules and nested repositories

When awman checks a checkout on your machine for changes, it does not run Git inside submodules or other Git repositories in it, because awman uses the settings of the outer repository, not those of an inner one. Git and awman only read which commit is checked out there. So:

- **Status and changed files.** A submodule is listed when it is at another commit. Uncommitted edits inside it are not listed, in the TUI, in prompts or in command results. An untracked repository is listed as one directory.
- **"Not checked" notice.** Where a clean checkout matters (before a worktree is created, merged, fast-forwarded or published, and when a kept checkout is reported), awman warns for each submodule with files on disk and each untracked repository: `<path>: awman did not check inside this submodule/nested repository`. Look there yourself with `git -C <path> status`.
- **Worktrees are kept.** awman does not remove a worktree that holds one, also when you choose discard or cleanup after a merge. It names the path and the `git worktree remove --force` command to use when you need nothing in it. `awman clean` likewise keeps an ended API session whose clone holds one. (`--on-existing-worktree recreate` still deletes the worktree.)
- **No automatic stash.** `git stash` always looks inside submodules, so awman does not stash a merge target that holds one: the merge stops, the worktree is kept, and you stash or commit the changes yourself.
- **Merges.** awman computes a merge from the commits and then updates the files of the merge target, so no Git command runs inside a submodule or nested repository. The merge is computed without a submodule's settings and history; when Git updates the files, it looks up which commit is checked out there. A submodule that moved to different commits on both sides is therefore always a conflict. A merge that would delete a submodule's files, or files of a nested repository (a bare one included), to put another file there stops before it changes anything. See [Worktree merge-back](05-workflows.md#worktree-merge-back).
- **Commits.** When awman commits a checkout, it records the commit that each submodule has checked out, but not uncommitted work inside it, and leaves an untracked repository out. A warning names each of them. awman reads the submodule's commit itself instead of asking Git; if it can't, the submodule keeps the commit that the index has for it, and the warning says why.

awman can read the commit when the submodule's Git directory is where Git puts it: a `.git` directory in the submodule, or a directory below `modules/` in the Git directory of the checkout. It does not read it through symbolic links, from a Git directory elsewhere, from a linked worktree of another repository, or from the `reftable` ref format. Use `git add <path>` to record the commit in these cases.

An empty submodule directory, as in a new worktree, does not count.

### Session worktrees

`chat` and `exec prompt` can also run in a worktree with `--branch`, `--pr` or `--worktree <name|path>` (see [Agent Sessions](03-agent-sessions.md#--branch---pr-and---worktree)). The agent's changes land in a linked worktree of your repository under `~/.awman/worktrees/`, not in your checkout. Unlike a workflow worktree, awman keeps it afterwards: there is no merge or discard prompt, and you remove it yourself with `git worktree remove`.

- **What is mounted.** The container gets the worktree plus the repository's main `.git` directory in the [protected layout](#git-in-agent-containers) (shared objects and refs writable, worktree registrations and linkage read-only), because a linked worktree stores its history there. Nothing else from your checkout is mounted, and never a parent directory. A checkout that isn't a real linked worktree of this repository (for example a path you point `--worktree` at that belongs to another repository) is refused.
- **Your checkout's configuration applies.** Repo config, trust decisions for custom agents, network policy narrowing and overlays all come from the checkout you ran the command in, in full. The config inside the worktree is never read, so a branch or pull request cannot change how its own session is launched.
- **Local only.** These flags are accepted on the CLI and in the TUI. The HTTP API, including remote and worker routes, rejects them, so a remote caller cannot choose a host directory to mount.
- **Remote access from the host.** To check and fetch a branch or pull request, awman runs `git ls-remote` and `git fetch` on the host against your repository. Because an agent can write your repository's `.git/config`, awman refuses to contact the remote when that repository-level (local or worktree) config sets a program or credential source for transport: `core.sshCommand`, `core.gitProxy`, `core.askPass`, a `credential.helper`, `remote.<name>.vcs`, `uploadpack`, `receivepack` or `proxy`, or an `http` proxy, TLS certificate/key/CA, `sslVerify`, cookie file or resolve override. The error names the key; remove it, or move it to your global Git config, which awman trusts. SSH runs in batch mode so it can never prompt, and each network call is limited to five minutes.
- **Git content drivers.** Host-side Git never runs LFS or other configured filters, so files stored with Git LFS or a similar filter may be checked out as pointer files in a new worktree. Fetch the real content yourself (for example `git lfs pull` inside the worktree) before starting the session.

### Host-side Git

Git commands awman runs on the host (creating worktrees, merging back, committing) are set up not to execute repository-supplied code: hooks (including hooks defined in Git configuration), fsmonitor, external diff/merge drivers and content filters are disabled, and so are commit, tag and push signing and automatic maintenance. Commits awman makes on the host are therefore unsigned; sign them yourself afterwards if your branch policy requires it. Git commands an agent runs inside its container use the repository's normal configuration.

On macOS and Linux, commands that compare, merge or write files use a copy of the repository's Git settings from the start of the operation. On Windows, and for the other commands, awman reads the settings again right before each command. Let agents finish before you merge or commit through awman, because files they write meanwhile can stop a merge.

This needs Git 2.31 or newer on the host. awman refuses to run an older Git in a repository and names the version it found; update Git and retry. Worktree sessions need Git 2.36 or newer, and merges Git 2.38 or newer: merging a worktree back, and `merge_refs` of remote sessions. awman also refuses a repository whose Git configuration has a conditional include (`includeIf`) that names something other than a regular file, such as a pipe or device, or more than 64 conditional files. The error says what to change.

### Edge cases

| Situation | Behaviour |
|-----------|-----------|
| `git` < 2.31 | Error: "awman needs Git 2.31 or newer on the host", with the version found |
| `git` < 2.38 | Merges only: nothing is merged, the error names the version found, and the worktree is kept |
| Detached HEAD | Warning printed; worktree created from current commit; continues |
| Branch exists, no worktree dir | Worktree created using the existing branch |
| Merge conflict | Error with manual resolution instructions; worktree kept |
| Combined with `exec workflow` | All workflow-step containers share the same worktree |
| Combined with `--overlay ssh()` | Both flags apply independently |

### Examples

```sh
awman exec workflow path/to/workflow.toml --worktree                              # isolated run; prompt to merge after
awman exec workflow path/to/workflow.toml --worktree --overlay "ssh()"            # worktree + SSH keys in container
```

---

## Overlay mounts

Overlays extend the base isolation model: they are the *only* supported way to give a container anything beyond the project mount. There are six kinds — `dir()`, `env()`, `skill()`, `ssh()`, `context()`, and `docker()` — and they can come from global config, per-repo config, `AWMAN_OVERLAYS`, `--overlay` flags, or an individual workflow step. `docker()` is different from the rest: only your own command or global configuration can grant it (see [Docker socket access](#docker-socket-access)). [Overlays](08-overlays.md) is the full reference for the syntax, the five sources, and the merge and conflict rules; this section covers only what they mean for security.

**What an overlay can and cannot reach.** With overlays in play, the agent can access your Git repo **plus exactly the listed overlay directories, variables, and skills** — nothing more. There is no wildcard that exposes the host filesystem, and no overlay type that grants a shell on the host.

**Skills and your repositories.** awman never hides folders in a mounted repository, so an agent can discover skills in any repository it can read. Skill name collisions [warn and never block a launch](03-agent-sessions.md#skill-collisions-and-warnings); an agent can already read every file in a mounted repository, so treat skills in repositories you do not trust the way you treat their code.

**Read-only by default.** `dir()` mounts default to `:ro` when no permission is given. Only use `:rw` when the agent genuinely has to write there, and only with agent images you trust. Skills overlays are **always** mounted read-only regardless of source, so an agent can never modify a skill file.

**Missing paths fail closed.** If an overlay's host path does not exist at launch, awman stops before starting any container, rather than letting the runtime create an empty mount source:

```
overlay host path '/data/reference' does not exist (resolved to '/data/reference')
```

**Sources awman refuses.** A `dir()` overlay is inspected before any container starts and the launch stops with `launch cannot mount '<path>': <reason>` when the source:

- is, contains, or is a parent of a container runtime control socket (the Docker, Podman or containerd sockets, `DOCKER_HOST`, your runtime directory), or holds any other socket, FIFO or device file. A `dir()` overlay never provides Docker access, with or without a `docker()` grant;
- holds more than 50,000 entries, which is too many to inspect. Mount a narrower directory;
- is writable (`:rw`) and contains a file with more than one hard link, because awman cannot tell which other names that file has.

A writable overlay of a Git checkout or of anything inside a Git directory is refused as well (`Git workspace <path> requires a protected Git mount plan`), and so is any overlay, writable or not, that reaches the Git metadata of the checkout the session works in. The inspection happens once, at launch: a socket that appears in a mounted directory afterwards is not detected, so do not mount directories that hold live runtime state. A writable overlay of a folder that merely contains other repositories is not refused; the agent can change those repositories, including their Git metadata.

**Everything is printed.** Like `ssh()` and `docker()`, every overlay mount appears in the runtime command awman prints before it executes, so you can always see exactly what a container was given. Values of `env()` overlays are masked as `***`.

Two overlay types have host-access implications significant enough to document on their own: [SSH key access](#ssh-key-access) below, and [context overlays](08-overlays.md#context-overlays-in-depth), which mount a writable directory shared across sessions.

---

## Workspace exclusions

[Workspace exclusions](07-configuration.md#workspace-exclusions) replace a directory of the mounted checkout with empty, container-private storage, so the agent can install its own `node_modules` without reading or changing yours.

- **Lifetime.** The storage is created empty for each container and discarded when the container ends, whether it exits, fails, is cancelled or killed. Nothing is copied in from your host or the image, and nothing is written back. Every new container starts empty, including retries and later workflow steps. The storage is memory-backed, so a large dependency tree counts against the container's memory.
- **Read-only.** With `--read-only-workspace` (or a read-only step) the excluded directory is empty and read-only too; the agent cannot install into it.
- **Host untouched.** awman never renames, moves, deletes or creates anything in your checkout to enforce a rule. If the runtime cannot deliver the view, the launch is refused before execution, naming the runtime, the path and the reason; awman does not switch runtimes or expose the host path instead.
- **Overlays.** A configured overlay that would expose an excluded path is skipped with a warning; an explicit `-o` overrides the conflicting part for that launch. See [Overlays and workspace exclusions](08-overlays.md#overlays-and-workspace-exclusions).

**What exclusions do not protect.** They hide the named paths of the live checkout from the session, nothing more:

- `package.json`, lockfiles and every other file next to an excluded path stay live and shared with your host.
- Content already committed to Git history, or reachable through the Git metadata the session can read, is not hidden.
- Content baked into the agent image is not hidden.
- Separately granted access is not limited by a rule: with `--overlay 'docker()'` the agent can use the host Docker daemon to mount any host path, and an explicit `-o` overlay can re-expose an excluded path.

Do not use exclusions as a secret-hiding mechanism.

## Git in agent containers

On Docker, Apple Containers and the builtin microVM, a writable session works directly in your checkout. You can inspect changes, stage and unstage files, commit, create branches and switch branches. The host sees the same index and commits immediately. Use `--read-only-workspace` for inspection only.

awman mounts the worktree registry read-only. In a linked worktree it also mounts the common Git directory read-only, then gives Git write access to the selected worktree’s own state and the shared objects, refs and ref logs. The selected `.git` pointer is readable at both its workspace and host paths so Git can recognize the worktree during pruning. Other checkout directories stay outside the mount.

Manage worktrees and run maintenance such as `git gc` on the host. In linked sessions, changing repository configuration, packing refs, deleting or renaming branches, and setting an upstream with `git push -u` can fail because Git needs to write to the common directory.

**Protection is best effort.** Agents can change shared history, including refs used by other worktrees. Two agents in one checkout can change the same files and index. Filesystem aliases, changes to mount points by the host, guest mount privileges and the `docker()` grant can defeat protection. Restart the session if you remove the last linked worktree and then create another, so the new registry is mounted read-only.

### Runtimes and refusals

On Windows, linked worktrees in Default workflows run without Git metadata and named projects refuse linked checkouts. See [Git protection by runtime](11-runtimes.md#git-protection-by-runtime).

Launches stop before any agent starts, with a message naming the cause:

| Message | What to do |
|---|---|
| ``runtime `<runtime>` cannot protect Git worktree metadata for <path>. Select a runtime with nested mounts or a non-Git directory.`` | Use Docker, Apple Containers or the builtin microVM for Git checkouts |
| `unsupported Git layout for <path>: <reason>` | The repository layout is not one awman can protect; the reason says why |
| `overlay <host path> exposes protected Git metadata of <repository>` | A `dir()` overlay points at a repository's Git directory; remove or move it |
| `<container or run> was created without the current Git metadata protection; stop and recreate it (the checkout at <path> is kept)` | See below |

**Older containers.** A container, `--worktree` run or saved workflow run that was created before this protection existed is never reused or resumed, because it still has the old read-write mounts. Stop and remove the container (or start the run fresh) and launch again; awman does not migrate or repair anything, and your checkout is kept as it was.

---

## Docker socket access

The `docker()` overlay mounts the host Docker daemon socket into the agent container, so the agent can build and run Docker containers itself. It replaces the removed `--allow-docker` flag.

### Host Docker access: `docker()`

```sh
awman exec workflow path/to/workflow.toml --overlay 'docker()'
awman chat -o 'docker()'
awman ready --refresh --overlay 'docker()'
```

Quote it: parentheses are shell syntax. `docker()` takes no arguments; `docker(/path)` is refused with `invalid overlay spec 'docker(…)': docker() takes no arguments`. To grant it for every run, add `"docker()"` to `overlays` in `~/.awman/config.json` (see [Overlays](08-overlays.md#docker)).

**Migrating from `--allow-docker`.** The flag is gone on every command and in API requests. Using it stops the command before anything is launched, with:

```
--allow-docker has been removed. Pass --overlay 'docker()' instead (or add "docker()" to `overlays` in ~/.awman/config.json). See docs/08-overlays.md.
```

Replace `--allow-docker` with `--overlay 'docker()'` in scripts, aliases and CI.

### When to use it

Use it when the task requires the agent to:

- Build Docker images (e.g. testing your app's Dockerfile)
- Run Docker containers (e.g. starting a local database for testing)
- Interact with the Docker daemon in any other way

### What happens

The socket mount appears in the printed `docker run` command:

| Platform | Mount |
|----------|-------|
| Linux / macOS | `-v /var/run/docker.sock:/var/run/docker.sock`, plus `--group-add <gid>` of the host's `docker` group when it exists |
| Windows | `--mount type=npipe,source=\\.\pipe\docker_engine,target=\\.\pipe\docker_engine` |

Before each agent that has the grant starts, awman prints this warning to stderr (the status log in the TUI, a warning event over the API, prefixed with the step name when a workflow step starts its agent). It is printed once per agent however many sources asked for `docker()`, and `--json` or headless mode do not hide it. When a workflow sends its next step to an agent container that is already running, the warning is printed again before that step's prompt, without the step prefix:

```
awman warning: docker() gives the agent access to the host Docker daemon. It can start containers with additional host mounts and modify files outside this workspace, including other worktrees' Git metadata. Worktree mount protection does not cover this access.
```

### Who can grant it

The grant takes effect only from the command you type or from your own global configuration: `--overlay 'docker()'` / `-o 'docker()'`, `--set overlays=…`, the `AWMAN_OVERLAYS` environment variable, or `overlays` in `~/.awman/config.json`. A grant applies to every agent in that command.

A `docker()` entry in a repository's `.awman/config.json`, a project or task config, a workflow file, a generated workflow or a squad task is only a **request**. Without a grant from you the run continues without Docker access and warns:

```
docker() in <source> does not grant host Docker access; pass --overlay 'docker()' or set it in ~/.awman/config.json
```

### Security note

Mounting the Docker socket gives the agent root-equivalent access to your host: it can start containers with any host mount, delete images, and interact with any running container. That reaches outside the workspace, including other worktrees' Git metadata, so the [Git linkage protection](#git-in-agent-containers) does not apply to an agent holding it. Only grant `docker()` for tasks that genuinely require it and when you trust the agent and work item. awman never mounts the socket without an explicit grant.

**Refusals.** `docker()` is refused with a read-only workspace (`--read-only-workspace`, or `--plan` in a named project) (`docker() gives the agent the host Docker daemon, which can write to the workspace`), and on runtimes with no Docker bridge, whichever source declared it. Apple Containers and the builtin runtime have none; the builtin message names `docker() (Docker socket bridge)` as unsupported on the builtin runtime. Agents that must build or run containers need the Docker runtime, with a writable workspace. As defense in depth, every mount the builtin runtime creates (including overlays) is checked before the VM starts: only regular files and directories can be shared into a guest, so a socket, FIFO, or device node can never be bridged by mistake.

---

## SSH key access

Use the `ssh()` overlay to mount your host `~/.ssh` directory read-only into the container, so the agent can authenticate with remote Git servers using your existing SSH keys.

### When to use it

Use `--overlay ssh()` when the task requires the agent to:

- Clone private repositories over SSH
- Push branches or tags to a remote
- Run `git fetch` / `git pull` against SSH remotes

### What happens

awman checks that `~/.ssh` exists (launch fails if it doesn't) and mounts it read-only at `.ssh` in the image user's home, for example `-v /home/user/.ssh:/home/awman/.ssh:ro`, which appears in the printed command. The agent can use your keys but cannot modify them.

An `ssh()` overlay deliberately mounts the whole directory when you configure it in an overlay source. Workflow prerequisite checks also support a narrower, read-only mount of a selected key after you choose it, or the whole directory after you explicitly choose that option. A repository's `workflows.prerequisites.ssh.key` is only a suggested key; repository config cannot grant SSH access by itself. See [Workflow prerequisites](05-workflows.md#workflow-prerequisite-checks).

### Security notes

- SSH key permissions must be correct on the host (`600` for private keys); Docker bind mounts inherit host permissions
- Only use the `ssh()` overlay with agent images you trust

### Examples

```sh
awman exec workflow path/to/workflow.toml --overlay "ssh()"              # agent can push/pull over SSH
awman chat --overlay "ssh()"                                             # freeform session with SSH access
awman exec workflow path/to/workflow.toml --worktree --overlay "ssh()"   # combine with worktree isolation
```

When used with a workflow, the SSH directory is mounted into every workflow-step container. The workflow prerequisite flow instead scopes its selected key mount to the steps that need SSH access.

## Workflow credentials

Workflow credential grants are scoped to the current run, repository, remote, credential type, and the setup or teardown steps that need them. A selected SSH key is mounted read-only only for the relevant step containers. A granted GitHub token is passed only to the relevant PR, HTTPS-push, or API-polling step. awman redacts granted tokens from workflow output. Remembered choices store decisions only in `~/.awman/prerequisite-grants.json`; they do not store keys or token values, and each decision is limited to its repository, remote, and credential type.

Grants never reach `run_shell` or `run_script` steps, main agent steps, `on_failure` remediation agents, or dynamic and squad leaders. A selected SSH key is mounted read-only as `~/.ssh/awman_push_key` with `IdentitiesOnly=yes` and a private writable copy of `known_hosts`. Credentialed Git transport pins the approved URL and ignores checkout-supplied hooks, URL rewrites, credential helpers and SSH commands; HTTPS credentials are answered only for the approved host and path. A new destination needs a fresh decision.

If you configure `workflows.prerequisites.githubToken.acquire.argv`, awman may run that token command on the host. It runs an argv list without a shell, with a timeout and bounded output, and the process group is cleaned up on every exit. The tool must be an installed program outside any Git checkout; known agent binaries (including configured custom agents), shells, interpreters and launch wrappers are refused. Approval binds the argv, the resolved executable and its content, and awman runs a verified private copy, so changing the installed program requires a new approval. A repository-configured command is approved by its argument-list hash before use. Approving a tool also trusts whatever it runs, so never approve one that delegates to an agent. The token is held as a secret, never written to config or logs, and redacted from all workflow output. See [Workflow prerequisites](05-workflows.md#workflow-prerequisite-checks) and [Configuration](07-configuration.md#workflow-prerequisites).

### API command secrets

An API command may include a `secrets` map for values requested by an
`env(NAME)` overlay. The map is limited to 32 entries; each non-empty value is
at most 8192 bytes and contains no NUL. Names are at most 128 bytes and must
match `^[A-Z_][A-Z0-9_]*$`. A command secret overrides the daemon's host
environment for that matching overlay variable. It is delivered only when the
overlay asks for that name; repositories and workflows that request an
environment variable are trusted recipients of its value.

Command secret values are held in daemon memory, not command rows or
idempotency records. A daemon restart drops them. A queued command that still
has a names-only marker but no in-memory values fails before dispatch with
`secrets_lost`; submit it again with the values. awman redacts registered
values of 8 or more characters and common encodings from command events, logs, and structured results,
including JSON data and map keys. This protects awman-published text and
records; it does not sanitize arbitrary artifacts. Files in `/awman/output`
and terminal bytes are not redacted. Do not write secrets to output files or
print them to a terminal.

Values passed through `env(NAME)` become part of the receiving process or
container environment. The receiving runtime and its operators can inspect
that environment, so environment delivery is not a boundary against a trusted
recipient or runtime administrator. Exact-value redaction also cannot prevent
deliberate exfiltration or every novel encoding. Do not treat log redaction as
a substitute for limiting which command and workflow receives a secret.

Remote API sessions may also supply `git_auth` for Git clone, fetch and
push-back. Those credentials remain in daemon memory and are served to Git via
a private local credential channel; they are not placed in Git process arguments or
environment variables. Git workflow steps receive a temporary, memory-only
credential cache scoped to the session's repository. This works across container
and microVM boundaries without mounting a host socket. Matching push and pull
steps also use the session credential during preflight. PR creation uses it for
Git operations and requires a separate GitHub API token. A phase container that receives the credential is trusted
with the reusable credential. After daemon restart, the credential is lost and
the session fails closed with `credentials_lost`; create a new session and
provide credentials again.

---

## The daemon engine

When the TUI runs on the [daemon engine](19-engine-and-frontends.md), nothing about containment changes: agents still run only in containers, with the same mounts and checks.

- **Shell environment.** So that commands behave as they would in your own shell, the TUI sends its environment to the engine when it connects. The engine keeps it in memory for that instance only; it is never written to disk, config, the database or logs, and it is dropped when the instance ends. It is not passed wholesale to containers: containers receive only what they would receive from a builtin TUI.
- **Secrets.** Secret dialog answers (such as a token you type) are sent only over the local socket and are redacted everywhere else.

---

## Command transparency

Every command awman issues to the underlying runtime is printed before it executes — in command mode to stdout, in TUI mode as the first line of the execution window.

```
$ docker build -t awman-myapp:latest -f Dockerfile.dev /path/to/repo
$ docker run --rm -it \
    -v /path/to/repo:/workspace \
    -w /workspace \
    -v /tmp/awman-claude-dir-a1b2c3/.claude:/home/awman/.claude \
    -e ANTHROPIC_API_KEY \
    awman-myapp-claude:latest claude "Implement work item 0001..."
```

With the Apple Containers runtime, the same commands are shown with `container` instead of `docker`. The builtin runtime has no container CLI; see [Runtimes](11-runtimes.md#builtin-microvm-experimental).

Credential values are never printed. Env-delivered agent credentials render as a bare `-e VAR_NAME`: the value is passed from awman's own environment to the container CLI process, never through argv. Claude's OAuth credential is a file (see [Live credential refresh](#live-credential-refresh)), so only the staged directory's mount path appears. Variables you configure yourself (`env()` overlays, `envPassthrough`) render as `VAR_NAME=***`. Everything else is shown in full.

---

[← Agent Sessions](03-agent-sessions.md) · [Next: Workflows →](05-workflows.md)
