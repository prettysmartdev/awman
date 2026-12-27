# aw (agent-wasm) fixtures

Small synthetic inputs for the `aw` built-in agent (work item 0179). They are
written by hand from the upstream **source** at aw commit
`865cf6d931f9a43afaf596b4e7cff790016e0c81980512c5772d9329229ddce4`; nothing here
was produced by running aw, and nothing comes from a real HOME, key, session or
host installation.

Rules for anything added here:

- No real secrets, user paths, release checksums or component digests. Every
  `sha256` in a lock is either a repeated-digit placeholder (`aaaa…`) or the
  hash of a synthetic fixture file. None is a published aw digest.
- `.wasm` files are text placeholders, not components. Nothing outside
  `journey/` is executed.
- Component versions are written `@0.3` (the release this integration targets).
  The reviewed source still renders `@0.2` because its development version had
  not been bumped; the published v0.3.0 strings are re-checked in Pass B.
- Guest paths are awman's: workspace `/workspace`, home `/home/awman`.
- Files that Git cannot or should not hold (symlinks, FIFOs, hard links,
  multi-megabyte transcripts) are built by tests in private state from the
  recipes in the per-directory notes.

| Directory | Contents | Upstream source it mirrors |
|---|---|---|
| `manifests/init-files` | what `aw init` writes with file access and manifest tools accepted; complete sibling lock | `crates/aw-command/src/init.rs` |
| `manifests/init-minimal` | model only: no `{add-dir}` grant (AW0162), **no lock** (recorded absence) | same |
| `manifests/shell-skills` | user-added `aw:tools-shell` and `aw:skills` | `docs/03-manifests.md` |
| `manifests/other-name` | `other.toml` → `other.lock`; the `aw.lock` beside it is a decoy | `crates/aw-data/src/lock.rs` (`lock_path`) |
| `manifests/local-component` | `path = "components/lint.wasm"`, pinned in the lock | `docs/03-manifests.md` (`[[hook]]`) |
| `manifests/local-component-unpinned` | the same component with no lock and no `sha256` | same |
| `manifests/process-config` | process hook `config.file` relative to the **first fs grant** (`tools/.mcp.json`); `.mcp.json` beside the manifest is a decoy | `crates/aw-data/src/resolve.rs` (`referenced_files`, `referenced_host`) |
| `manifests/process-config-absolute` | absolute `file` mapped through a grant's `guest` path | same |
| `manifests/process-config-escape` | `file` with a `..` part: names no file | same |
| `manifests/plugin` | plugin tree with an executable, a skill, `mcp.json` and a hook; `tree-digest.json` holds the digest with and without the executable bit | `crates/aw-data/src/plugin.rs` (`tree_digest`) |
| `manifests/secrets` | nested secret references and look-alikes; `expected-references.json` | `docs/03-manifests.md` (Secrets) |
| `manifests/status-off`, `osc-off` | program status suppressed by the manifest | `docs/03-manifests.md` (`[aw.terminal]`) |
| `manifests/paths-relocated` | `[aw.paths]` moving state and data | `crates/aw-data/src/paths.rs` |
| `manifests/requires-newer` | `requires` this aw does not satisfy | `docs/03-manifests.md` (`[aw]`) |
| `manifests/renamed-gate` | default gate removed, `aw:gate-ask` re-added as hook `approvals` | `guest/components/aw-gate-ask` |
| `host-home/dot-aw` | `~/.aw` layout: `manifests/`, `plugins/` (to copy) and `state/trust`, `cache`, `data` (never copied) | `crates/aw-data/src/home.rs` |
| `host-home/xdg` | `~/.config/aw` layout | same |
| `host-home/dot-aw-empty-with-xdg` | a `~/.aw` with no manifests still wins over XDG (the `.gitkeep` only keeps the directory in Git; tests may remove it to make the directory truly empty) | same |
| `sessions/state` | an aw state directory: `sessions/<uuid>/{session.json,conversation.jsonl,blobs/,hooks/<hook>/<key>,lock}` | `crates/aw-data/src/session.rs`, `session/record.rs` |
| `sessions/malformed` | records that validation must reject | `session/record.rs` |
| `sessions/large-transcript.json` | recipe for a multi-megabyte transcript and blob beside a small record | — |
| `gate-state` | bytes of gate-ask's `always-by-origin` key | `guest/components/aw-gate-ask/src/lib.rs` |
| `osc` | OSC 7501 streams (including the app-less `7501;state=clear` and split records) and suppression precedence | `crates/aw-cli/src/osc.rs`, `crates/aw-command/src/terminal_state.rs` |
| `errors` | aw error reports awman must pass through unchanged (AW0114, AW0162, AW0152, AW0500, AW0509) | `crates/aw-command/src/error.rs`, `crates/aw-cli/src/render.rs` |
| `journey` | `model.pl`, a scripted Chat Completions server, and `aw`, the launcher that starts it beside the released aw inside the journey containers | `crates/aw-test/fixtures/openai` |

## Sessions in `sessions/state`

| ID suffix | What it is | Expected profile outcome |
|---|---|---|
| `…0a` | workspace manifest; state of the default gate (`gate/always-by-origin`), `context-system` (`project/warned`) and `skills` (`active`, `allowed`, `pending`) | retained without `always-by-origin`, `allowed`, `pending` |
| `…0b` | gate renamed to `approvals` (pair with `manifests/renamed-gate`) | retained without `approvals/always-by-origin` |
| `…0c` | plugin hook `devtools:lint` (directory `devtools%3Alint`) with its own `deny-list` | not retained: unqualified state |
| `…0d` | custom hook `policy` with restrictive-looking `rules` | not retained: unqualified state |
| `…0e` | host-home named manifest `default` | retained |
| `…0f` | recorded against fork `workspace-fork-1` in the discarded private config | resume refused: manifest no longer exists |
| `…10` | small record for the large-transcript recipe | retained; never parsed as a whole |

The `lock` file in `…0a` is aw's per-session process lock and is never retained.
