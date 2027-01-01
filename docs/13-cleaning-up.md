# Cleaning up

`awman clean` finds what earlier awman runs left behind, shows you the list, and deletes only what you approve:

```sh
awman clean              # review and confirm
awman clean --dry-run    # preview only
awman clean --yes        # delete without a prompt
awman clean --squad-env  # also offer the saved squad environment
```

It removes only what it can show is awman's and no longer used. When it cannot tell, it keeps the item and says why. It never runs a blanket prune.

## Where it looks

One run covers every store on this machine, whatever `runtime.kind` selects:

- **Docker**, at the local endpoint your Docker CLI currently uses (`DOCKER_HOST`, `DOCKER_CONTEXT` or the current context). Remote (TCP or SSH) engines and other contexts are not cleaned.
- **Apple Containers**, on macOS.
- **The builtin runtime's** state directory (`runtime.builtin.stateDir`, by default `~/.awman/builtin/`).
- **awman's data** (`~/.awman/` by default), the saved workflows of the repository you run it from, and, with `--squad-env`, the OS keychain.

If an inventory cannot reach its runtime, it reports the reason under **Skipped**. Everything else is still cleaned. `awman clean` does not start any service.

## Reading the plan

The plan has three parts, **To remove**, **Retained** and **Skipped**, followed by totals. Each entry is grouped by category and shows its name, store, size and, when it is kept, the reason:

```
To remove:
  Orphaned worktree directories (1):
    - awman-fix-login [awman data (…/worktrees)] 2.0 MiB
Retained:
  Runtime images (1):
    - awman-web:latest [Docker (unix:///var/run/docker.sock)] 900.0 MiB logical, reclaimable unknown: owning repository or task cannot be proved absent
```

| Size | Meaning |
|---|---|
| `2.0 KiB` | Measured |
| `about 2.0 KiB` | Estimate |
| `900.0 MiB logical, reclaimable unknown` | The object's full size. Parts may be shared with others, so the space you would get back is not known |
| `size unknown` | No figure is available |

Totals count shared storage once and report reclaimable and logical sizes separately. A total that leaves out unknown sizes says `at least` and how many are unknown.

## What it removes

| Category | Removed when | Kept, for example, when |
|---|---|---|
| Stopped Docker containers and builtin sessions (with their disks) | awman created them and nothing needs them again | running, belongs to a resumable workflow, an open API session or an unfinished settings profile, or carries no awman ownership label |
| The [Docker network](11-runtimes.md#docker-network) `awman-agents` | no container is on it, running or stopped. awman creates it again when it needs it. A container that starts at that very moment can fail with `network … not found`; start it again | a container still uses it, or awman did not create it |
| Docker images and builtin image registrations | awman built them for a [project](07-configuration.md#the-project-folder-build-context) you have since deleted, and nothing uses them | see [Images](#images) |
| Docker worker [lease images](17-workers-and-work-servers.md) | no active lease or other work uses them | in use by a lease |
| Builtin extracted layers and downloaded archives | nothing refers to them, and no image is being built or imported | in use by a sandbox, snapshot, retained image or build |
| Orphaned worktree directories | Git no longer registers them and deleting them loses nothing | they contain uncommitted or unpushed work, or still have a `.git` entry |
| Completed workflow state (this repository) | every step, setup and teardown action finished | the run failed, was cancelled or interrupted and can be resumed |
| Workflow context directories | the run is finished, or its saved state is gone | the run is active or resumable, or awman cannot tell where its state is |
| Ended API session data | the database confirms closure or purge and no work is pending | a daemon may be running, a command workflow can resume, or a clone lacks Git history, holds unpublished work or contains a checked-out submodule |
| Old database migration backups | the migration has finished | migration is incomplete or its lock is busy |
| Saved squad environment | only with `--squad-env` | |

Removing an **ended API session** deletes its whole directory on the server, including command logs, output files and a remote session's clone. Copy anything you need first.

### Worktrees

`awman clean` never removes a worktree that Git still has registered, including [session worktrees](04-security-and-isolation.md#session-worktrees) from `chat --worktree`; remove those with `git worktree remove`.

It handles leftover directories under the worktree root. Clean can finish a recorded removal. For other leftovers it checks the allocation record, requires the files to match the branch, and checks that a configured remote’s tracking branch contains the tip. Ignored files are kept too, since they can contain private work. Nothing is fetched to check.

### Images

Most images are kept on purpose, in Docker and in the builtin runtime. In particular:

- Images of an ordinary repository are kept, because awman cannot prove that the repository is gone.
- Images used by a project, squad task, worktree, resumable workflow or container are kept.
- While `runtime.builtin.builder.enabled` is on, the Docker or Apple Containers images the builtin builder needs are kept as `enabled builder source for <owner>`. See [Building from a local image source](11-runtimes.md#building-from-a-local-image-source).
- Docker images that lost their tag, have several tags, or were not built by awman under an `awman-` name are kept.
- Apple Containers can only remove objects by reusable names. Clean lists and keeps its stopped containers and images, including worker lease images.

Build caches and runtime volumes are not cleaned. They appear under **Skipped**.

## Squad environment

Plain `awman clean`, with or without `--yes`, leaves the [squad environment saved in the OS keychain](12-squad.md#persisting-values-across-a-restart) alone. Add `--squad-env` to include it in the same plan and confirmation (`awman clean --dry-run --squad-env` previews it). Values are never printed. If the saved environment changes during review, awman keeps the new copy. A running squad daemon keeps the values it holds in memory, but a restart loses the stored copy.

## Confirmation

`--dry-run` shows the plan and changes nothing. Otherwise one question covers the whole plan: `y` deletes; `n` or Esc keeps everything. In the TUI the plan appears in a scrolling review dialog. If nothing qualifies, awman shows what it kept or skipped, prints `Nothing to clean.` and does not ask.

`--yes` only answers the question. The plan is still printed and every safety check still applies. Use it in scripts or when input is not a terminal.

`awman clean` is not available through the HTTP API. It cleans the machine it runs on.

On Windows, filesystem cleanup is currently unsupported: worktree leftovers,
workflow state and context, ended API session data and migration backups are
listed and kept. They are never included in the proposed deletion total.
Runtime resources are assessed separately using each runtime's cleanup support.

## Results and exit status

Before deleting each item, awman checks it again. An item that came into use or changed since the preview is kept, and one that is already gone is reported as `already absent`. A failure does not stop the remaining items. The results list each proposed item as `deleted`, `already absent`, `retained`, `skipped` or `failed`, followed by totals. Running `awman clean` again is safe.

| Status | Meaning |
|---|---|
| `0` | Completed, nothing to remove, dry run or declined. Kept items and unavailable runtimes do not change this |
| `1` | One or more deletions failed |
| `2` | Confirmation was needed but no interactive input was available |
| `130` | Cancelled |

## Common questions

**An item I expected is retained.** Read its reason. Finish or cancel the work that refers to it and run `awman clean` again. An unreadable or corrupt record, such as a damaged workflow state file, can keep many items, because awman cannot tell what it refers to; the reason names the source. Stop the daemon to let ended API session data be removed.

**A settings profile is `closing`.** A profile left `closing` after an uncertain shutdown keeps its builtin session. Once the runtime is available, close it with `awman agents profile close NAME --agent AGENT`, then clean again.

**Sessions from another builtin protocol version** are kept. Clean them with the awman version that started them.

**Builtin disk space.** `awman clean` removes stopped sessions, unused layers and unused downloaded archives. You do not need to delete the download cache by hand. Imported images that are [kept](#images) stay, including those of ordinary repositories you no longer use. To reclaim that space too, you can remove the whole state directory as a last resort, after quitting every awman process and session that uses it. This deletes all imported images and every builtin session disk; the next `awman ready` imports images again.

[← Squad](12-squad.md) · [Back to contents](contents.md)
