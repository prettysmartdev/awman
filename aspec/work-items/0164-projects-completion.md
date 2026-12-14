# Work Item: Feature

Title: Projects — complete management, setup delivery, secondary publishing and queued jobs
Issue: (to be filed; follow-up to WI 0045 "awman projects")

## Summary:
- WI 0045's adversarial reviews (`review-security.md`, `review-behavior.md`) found feature gaps that
  fail closed today and are documented as limitations. This item completes them:
  1. Project management in every frontend (behaviour F11).
  2. Project-owned skills and agent-assisted authoring in project tabs (F08, F10).
  3. Explicit secondary-repository publishing and prelaunch worktree cleanup (F17, F15, security L15).
  4. Safe recovery of lease records left by a crash (security M3 part b).
  5. Target-issued admission for queued and remote named-project jobs (F07, security L1–L3).

## User Stories

### User Story 1:
As a: user

I want to:
create, list, show, rename, add/remove repositories, change the primary and setup source,
approve and delete projects from the CLI (`awman project …`, plus `--project` on chat/exec/ready/init),
the TUI and the web app

So I can:
manage projects without raw `daemon api` calls, and repair a project an agent edited
(NeedsApproval) after reviewing the binding diff.

### User Story 2:
As a: user of a project-owned setup

I want to:
have `<project>/.awman/skills` delivered to agents (and a competing repo `.claude/skills` not take
over), and run `edit` / `new spec|workflow|skill|agent` authoring agents in a project tab

So I can:
maintain project setup the same way as repository setup.

### User Story 3:
As a: user running multi-repository workflows

I want to:
publish a secondary repository through an explicit, separately authorised workflow action, and have
unused secondary worktrees cleaned up when chat/exec fail before launch

So I can:
ship changes across repositories without sharing the primary's credentials and without worktree
leaks.

### User Story 4:
As a: user whose awman process crashed during a project run

I want to:
have stale project lease records recovered automatically when nothing is still running

So I can:
edit or delete the project without removing `<data home>/project-leases/<id>/` by hand.

### User Story 5:
As a: user of the daemon queue or a remote target

I want to:
queue a chat/exec/workflow job in a named project and have it run later with exactly the
permissions, repositories and settings it was admitted with

So I can:
use projects with workers and remote daemons.

## Implementation Details:
- **Management (F11).** Register `project` catalogue commands over the existing
  `command::project::ops::ProjectOperations` (create/list/show/edit/approve/delete keep revision
  checks and drafts on error). Add a shared launch `--project <name|id>` selector. TUI and web get
  typed edit/approve/delete dialogs; approval shows the binding diff. Keep the M5/M6 rules: only the
  local owner approves, deletes or uses `--project`; non-owners see only projects inside their
  authorised directories.
- **Skills (F08).** One setup-source-aware skill discovery and delivery contract
  (`SkillDirs::from_setup_root`, `engine/overlay/skills.rs`) for each agent delivery mode.
- **Authoring (F10).** `edit/artifact.rs` and `work_item/spec_service.rs` reuse command-owned
  admission and `resolve_launch_plan`, and derive target and staging guest paths from the plan.
  Definition and Dockerfile trust checks are preserved. `new workflow|skill|agent` must not write a
  seed file before an admission that then fails.
- **Secondary publishing (F17).** Per-binding credential grants for explicit secondary push/PR
  actions: implemented by WI 0118; WI 0119 refuses a secondary push/PR without a publication block
  at preflight. Automatic publishing stays primary-only.
- **Prelaunch cleanup (F15/L15).** `prepare_project_worktrees` returns creation ownership and a
  guard. Chat and exec remove only newly created, unused worktrees on any prelaunch error, and run
  agent preflight before allocating worktrees.
- **Crash recovery (M3b).** On daemon or instance start and before delete/mutation, a marker whose
  owner lock is free is cleared **only if** no running container carries
  `awman.project=<id>` (runtime label query). Otherwise it is reported. Never clear an alive owner.
- **Queued and remote admission (F07, L1–L3).**
  1. `POST /v1/projects/{id}/admissions` on the target authorises every binding for the caller,
     resolves the plan, images and context identities, and seals a `ProjectRunSnapshot` in private
     storage (`data/project/run.rs`). It returns an opaque, target-minted token.
  2. Queued work stores only the token.
  3. The queue worker restores the snapshot by token, re-authorises the current caller and policy
     (including revocation, L3), re-verifies source identities and runs exactly that snapshot.
  4. Until this ships, `validate_project` keeps refusing any supplied token
     (`project_job_admission_required`).
  - L1: require owner approval or adoption before a `LocalOwner` launch of a project approved under
    another principal.

## Edge Case Considerations:
- Agent-edited metadata during management, stale revisions, deleted or moved bindings.
- Name/UUID collisions (now resolved in favour of the approved record).
- A crash while a container still runs (do not reap), and a remote daemon restart between enqueue
  and dequeue.
- Revoked API-key allowlists for queued jobs.
- Secondary repos without credentials.
- Windows remains unsupported for named projects.

## Test Considerations:
- Production-dispatch CLI journeys for each management command.
- TUI and web repair journey for a NeedsApproval project.
- Skill delivery per agent delivery mode.
- An authoring journey in a project-owned tab.
- Secondary push with and without a grant.
- Chat/exec second-repo failure cleanup.
- Crash-marker recovery with and without a labelled running container (fake runtime).
- Enqueue → alter project → dequeue/restart through the production API; forged, empty and replayed
  tokens refused.

## Codebase Integration:
- follow established conventions, best practices, testing, and architecture patterns from the project's aspec.

## Documentation
Update `docs/07-configuration.md` (Managing projects; remove the raw daemon-API workaround and the
manual lease-removal step), `docs/03-agent-sessions.md`, `docs/05-workflows.md`,
`docs/09-api-and-remote-mode.md` (project routes, admissions), `docs/14-command-reference.md`
(regenerated), `docs/02-using-the-tui.md`, and the former web app guide
(removed by WI 0156).
