# Work Item: Bug

Title: Fix custom-agent launch failures and missing settings in named projects
Issue: https://github.com/prettysmartdev/awman/issues/161 (follow-up to PR #162)

## Summary:
- Five defects remained in custom-agent launches from a named project after PR #162
  (compared with v0.15.1). Two stop or silently degrade ordinary agents: an approved
  global agent with a companion Dockerfile (Maki) cannot launch with project-owned setup,
  and an agent whose skills destination overlaps its settings directory (Pi with
  `skills_dir = ".pi/agent"` or `".pi"`) launches with an empty settings copy or is
  refused over an empty mount.
- The other three are a definition that has to copy almost its whole host settings
  directory (so unrelated history, links or sockets block the launch), agent image names
  that are invalid or shared between different agents (`pi`, `pi-`, `pi_`), and valid
  non-ASCII project names that fail prompt rendering after images were built.
- This work item fixes all five against the behavior of PR #162, with refusals moved
  before image preparation.

## User Stories

### User Story 1:
As a: project user

I want to:
launch an approved global or setup-local custom agent from a project tab with either
setup source

So I can:
use one agent definition everywhere without copying it into every project.

### User Story 2:
As a: agent author

I want to:
select the configuration my agent needs, and get an actionable explanation before image
preparation when a requested combination cannot be delivered safely

So I can:
ship a definition that launches reliably and never runs with silently missing settings.


## Implementation Details:

Decisions. The governing text is in `aspec/architecture/design.md`
("Agent image references", "One setup choice", "Pin, launch plan, mounts and prompt",
"Host settings delivery", "Skill sources and warnings"), `aspec/architecture/security.md`
and `aspec/uxui/cli.md` ("Custom agents in named projects").

1. **Global companion Dockerfile.** The approved source (definition plus companion
   `image.dockerfile`) is separate from the effective recipe. The effective recipe is always
   `<setup root>/.awman/Dockerfile.<agent>`, generated, companion-derived or hand-maintained,
   and with project-owned setup the launch view and prompt name it as
   `/awman/project/.awman/Dockerfile.<agent>`. The launch view no longer takes the
   companion's host path, so "Dockerfile outside selected setup" cannot be raised for an
   agent recipe. Approval, hash revalidation at render, no-follow reads and setup-mount
   confinement are unchanged. The global definition directory is never mounted and its host
   path is never in a prompt.
2. **Settings and skills mounts.**
   - A named project stages a skill carrier only when the resolved set has files. An
     existing but empty setup skill folder stages nothing.
   - Native host skills are excluded from the settings copy only when the skills directory
     is strictly inside the settings directory. `skills_dir` equal to or containing
     `host_dir` no longer excludes the settings tree.
   - With skills to deliver, `skills_dir` equal to or containing a settings directory is
     refused with `skill_destination_conflict`, naming both paths and suggesting a separate
     or nested destination. Nested and disjoint destinations keep settings writable and
     skills read-only.
   - `skill(NAME)` for an agent without `settings.skills_dir` is refused with
     `skill_delivery_unsupported`, naming the skill and `settings.skills_dir`.
   - Both refusals are raised by a pure check at admission (chat, prompt and workflow),
     before image preparation. The option builder's mount validation remains.
   - A carrier staged for a launch that is refused is released; zero pending carriers
     remain after any refusal.
3. **Host configuration selection.** New optional `settings.host_paths`: files and subtrees
   relative to `settings.host_dir`. Omitted keeps today's whole-directory selection; an
   empty list selects nothing. Validation: requires `host_dir`; at most 64 entries; each a
   non-empty normalized relative path of at most 1024 bytes (no absolute or drive-qualified
   path, `.`, `..`, empty component, backslash or control character); `<host_dir>/<entry>`
   not deny-listed; no duplicate or nested entries; literal, no patterns. It maps to the
   existing `HostSettingsSpec.paths`, so selection runs before traversal and is the same for
   staging, session-storage seeding and queued admission. Copy limits and file checks apply
   to what is selected; unsafe selected input stays fatal with the source and remedy. No
   layout guessing, truncation, live mount or write-back.
4. **Image references.** One function, `data::image_tags::agent_image_component`, names an
   agent in every reference. A name that is a valid OCI name component with no `.` and at
   most 64 characters is used unchanged. Any other name becomes `<stem>.<hash>`: the
   sanitized name cut to 51 characters with trailing separators removed (`agent` if empty),
   a `.`, and the first 12 hex digits of the SHA-256 of the original name. Repository,
   project-owned and lease references all use it. A hashed name can never equal an exact
   one, and never matches a reference an earlier version produced, so no ambiguous image is
   reused; an exact name's image left by another agent is caught by the existing
   `dev.awman.inputs` freshness check. Old images are not deleted; docs give removal and
   `awman ready --build` guidance.
5. **Unicode project names.** The project prompt bounds the name at 256 UTF-8 bytes
   (64 characters of up to four bytes), derived from the creation limit. JSON escaping,
   unsafe-character rejection and the other bounds (128-byte identifiers and slugs,
   512-byte paths) are unchanged.

## Edge Case Considerations:
- `skills_dir` equal to `host_dir` in a Default session keeps working: skills are mounted
  per skill at `<skills_dir>/<name>` inside the writable settings copy.
- With `skills_dir` equal to or containing `host_dir`, awman cannot tell host skills from
  settings, so host skills in that tree are copied into a named project unless the
  definition lists its configuration in `settings.host_paths`.
- A `settings.host_paths` entry that does not exist on the host is skipped. A listed entry
  that is a link, socket, hard link or foreign-owned file, or a listed tree over 32 MiB or
  5,000 entries, refuses the launch.
- Agent names with mixed separators (`a-_b`), triple underscores, trailing separators and
  names longer than 64 characters get hashed components (a hashed stem is at most 51);
  the agent component stays valid and at most 64 characters long.
- Lease image references use the same component; names of 33 to 64 valid characters change
  from the earlier 32-character truncation and are rebuilt once by content key.
- A project name of 43 three-byte characters and one of 64 four-byte characters render;
  names with control or formatting characters are still refused at creation and at
  rendering.
- `workspace.projects = false`, approval renewal, frozen queued-job inputs (a changed
  definition, including a changed `host_paths`, is `ConfigChanged`), no-follow reads and
  unsupported runtime or transport refusals are unchanged.
- The generated recipe header still records the definition's scope and path on the host.
  It is not part of the prompt. Changing the header format is out of scope.

## Test Considerations:
- Registered project custom-agent journeys (`tests/component/command/project/custom_agents.rs`
  and `custom_agents/`, suite `component-command`) cover Pi, Crush and Maki, both setup
  sources, global and setup-local scope and Default controls, through default-agent TUI chat,
  explicit chat, headless prompt and a workflow step.
- Assertions: runtime creation, image identity, guest paths, settings contents and
  permissions, project context exactly once, cleanup, zero launches and zero image builds on
  required refusals, zero pending skill carriers after a rejection.
- Focused tests beside the shared helpers: image component vectors, `host_paths` validation
  and selection before traversal, skill destination geometry, prompt name bounds.
- Apple Containers route with a stand-in on an authorized native host; unavailable
  infrastructure is recorded as blocked evidence. No host agent execution or live
  credentials.

## Codebase Integration:
- follow established conventions, best practices, testing, and architecture patterns from the project's aspec.
- `aspec/architecture/design.md`, `aspec/architecture/security.md` and `aspec/uxui/cli.md`
  were updated before the policy and schema changes.
- Use `awman-test-support`; register any new suite in `ci/gates.toml`.

## Documentation

After implementation is complete, update user-facing documentation in `docs/` to reflect the current state of the tool:

- `docs/15-custom-agents.md`: `settings.host_paths` with examples, settings and skills
  destinations, companion Dockerfiles in projects, image names and rebuild guidance.
- `docs/03-agent-sessions.md`, `docs/07-configuration.md`, `docs/08-overlays.md`: where
  behavior changes (project context recipe path, skill overlay refusals, project names).
- **Never create work-item-specific docs**; keep investigation notes in the issue.

See `AGENTS.md` for more guidance on documentation standards.
