# Using the TUI

awman has two execution modes:

- **TUI mode** — run `awman` with no arguments to open the interactive terminal UI. This is the primary interface for ongoing agent work: it supports multiple simultaneous sessions, live tab state, and a full in-process terminal emulator for agent output.
- **Command mode** — run `awman <subcommand>` directly from your shell. It executes the command and exits. Useful for scripting, CI, or quick one-off actions.

This guide covers TUI mode.

---

## Startup

When you run `awman` with no arguments, the TUI opens immediately in an alternate terminal screen. What happens next depends on your environment:

**Inside a Git repository:**

The TUI runs `awman ready` automatically on the first tab. This checks that your container runtime is available, that `Dockerfile.dev` and `.awman/Dockerfile.{agent}` exist, and that your agent image is built (or imported, on the builtin runtime). If anything needs attention, `ready` will guide you through it. Once `ready` passes, the TUI shows the welcome message and waits for your first command.

**Outside a Git repository:**

If the working directory is not inside a Git repository, the TUI runs
`awman agents status --watch` instead, streaming a live status view. Press
**Esc** to stop watching. This is useful for monitoring agents while away from
a project repository. Most agent commands require a Git repo — navigate to one
and open a new tab with **Ctrl+T**. You can also use **Ctrl+T** to open a
non-Git directory: awman keeps that directory as the tab's working directory
and starts the same live status view there.

In both cases, terminal raw mode, alternate screen, and mouse capture are enabled on entry and restored unconditionally on exit, even if awman crashes.

### Builtin or daemon engine

The TUI can run its work in its own process or on the daemon's engine (see [The Engine and Frontends](19-engine-and-frontends.md)). It looks and behaves identically on either; everything in this guide applies to both.

### Status in your terminal's tab bar

Supported terminals can show awman's activity and agent status in their tab bar. awman detects support automatically; other terminals continue normally. To turn reporting off for one run, use `awman --set tui.programStatus.emit=false`. Save `tui.programStatus.emit=false` in your config to keep it off.

---

## Layout

```
┌─ Tab 1: myproject ─────────┬─ Tab 2: myproject ──────────┐
│  exec workflow              │  chat                        │
└─────────────────────────────┴──────────────────────────────┘
┌─── ● running: exec workflow ───────────────────────────────┐
│ $ docker run --rm -it ...                                   │
│                                                             │
│  ╭─ 🔒 claude (containerized) ─────── myproj | 5% | 200mb ─╮│
│  │                                                          ││
│  │  [agent output here]                                     ││
│  │                                                          ││
│  ╰──────────────────────────────────────────────────────────╯│
│                                                             │
│  Ctrl-M toggle · Ctrl-W workflow · Ctrl-, config            │
└─────────────────────────────────────────────────────────────┘
┌─── command ──────────────────────────────────────────────────┐
│ > _                                                           │
└───────────────────────────────────────────────────────────────┘
  init  ·  ready  ·  chat  ·  new
```

The TUI is composed of three areas:

- **Tab bar** (top) — one entry per open session, with colour-coded state
- **Execution window** (middle) — shows command output; overlaid by the container window when an agent is running
- **Command box** (bottom) — where you type subcommands. On the [Squad dashboard](#squad) it is permanently inactive and the card grid holds focus instead.

A narrow [project strip](#the-project-strip) always runs down the left side; its last entry is [Squad](#squad).

The single row under the command box shows the working directory (or the
active worktree) in Default tabs. In a named project it shows the project name
and the last path component of each repository. Pinned to its right edge on every tab, the `squad ●`
indicator — a circle whose colour is the squad daemon's health (grey not
running, green healthy, yellow unreachable, blue a task is running, red a
task's last run failed). See [The squad indicator](12-squad.md#the-squad-indicator).

## Work queue panel

The TUI has a work queue panel bound to **Ctrl+Q**. Its controls are **↑ / ↓**
and **PageUp / PageDown** to move through rows, **Enter** to view item details,
**p** to pick an item, **r** to refresh, and **Esc** to close the panel or
return from the details view. Each row shows the item's title, its work
server, labels, priority and age, and a **for you** marker when the item is
assigned to this worker's owner. Queue listings can include a Markdown body
preview; servers without previews show the summary. When new items arrive while
the panel is closed, the status bar shows a badge such as
`2 new work items · 1 for you`. If one of several work servers cannot be
reached, the panel keeps listing the others and shows that server's error.

A picked run opens in its own tab, titled with the item's title and its
server (`Add OAuth login · infact`). If you close
a tab while its lease is active, choose whether to release the item, cancel
the run, or leave it running. The engine instance owns the prepared lease and
reports its final result after execution and publication.

The panel is controlled by the repository setting `tui.worker.enabled`, which
defaults to `false` and is read when the TUI starts:

```sh
awman config set tui.worker.enabled true
```

To enable it for one run only, start the TUI with
`awman --set tui.worker.enabled=true`.

When enabled, the worker reuses a running daemon's registration or registers a
manual worker for the instance lifetime. If the daemon starts or stops pulling
while the TUI is open, the TUI switches over between runs, so a server never
has two workers for the same machine. When a terminal uses XON/XOFF flow control, it may
consume Ctrl+Q before awman receives it. See [Workers and Work Servers](17-workers-and-work-servers.md)
for work server configuration and queue commands.

---

## Git Sidebar

Press **Ctrl+G** to show or hide changed files, line counts, and the current branch. The summary remains in the status bar when the sidebar is closed. The view updates automatically; on terminals narrower than 80 columns, awman keeps the sidebar hidden and shows the summary instead.

Refreshing the summary does not rewrite your Git index, whether the sidebar is open or closed, so it does not disturb staged changes or an agent working in the same checkout. A submodule is listed when it is at another commit; uncommitted edits inside it are not listed, because [awman does not run Git inside submodules](04-security-and-isolation.md#submodules-and-nested-repositories). If an agent reports that the index is missing, see [Git reports a missing index](11-runtimes.md#git-reports-a-missing-index).

---

## The command box

Type any awman subcommand and press **Enter**. Suggestions appear as you type; use **Tab** and **Shift+Tab** to choose one. The box accepts the same commands and flags as the CLI and keeps your input if validation fails. Use **Ctrl+Enter** or **Shift+Enter** for a new line. The [shortcut reference](#reference-all-keyboard-shortcuts) lists editing keys.

When the box is empty, the suggestion row shows the current directory or worktree. Press **↑** to focus the execution window and scroll command output.

### Quitting

Press **Ctrl+C** (or **q** in an empty, idle command box) to open the quit dialog. Press **Ctrl+C** again to quit, or **Esc** to stay. With multiple tabs, **Ctrl+T** in that dialog closes only the current tab. During a workflow, the first **Ctrl+C** asks whether to cancel it; a cancelled workflow can be resumed.

## The execution window

This window shows command progress, build output, and awman's messages. It is separate from the agent's [container window](#the-container-window). Press **↑** from the command box to focus it; use arrow keys, **PageUp/PageDown**, or the mouse wheel to scroll. Drag to select text and press **Ctrl+Y** to copy it. Press **Esc** to return to the command box.

### Status log

Awman's own messages appear in a collapsed line at the bottom of the execution window. Press **l** while the window is focused to expand or collapse the full log. Agent output appears in the container window. If a command crashes, the status log points to `~/.awman/panic.log` for the backtrace.

### Reviewing branch and worktree names

When a command is about to create a branch and worktree, the TUI opens a review dialog before anything is written, built or created. A **Branch and worktree names** block comes first, ahead of any prerequisite checks, even when every check is satisfied. It lists each repository (the primary one is marked) with its branch, worktree folder and destination path; long values wrap rather than being cut off. Values you changed are tagged `edited`, and names that are fixed show why: `explicit` (given with `--branch`), `pull request head`, or `reused`. A taken name shows a yellow `!` warning that says what it conflicts with, with the free alternative already filled in.

Press **Enter** to accept every name as shown, **n** to edit branch/worktree names, or **Esc** to cancel. The editor is a single list over all repositories:

| Key | Action |
|---|---|
| **↑ / ↓**, **j / k** | Move between Branch and Worktree fields, across repositories |
| **PgUp / PgDn** | Move ten fields |
| **Home / End** | First or last field |
| **Enter** | Edit the selected field (its text is filled in); **Enter** again saves it |
| **Esc** (while editing) | Discard that edit |
| **d** or **Esc** (not editing) | Return to the review, which shows the changes |
| **Ctrl+C** | Cancel the command |

Read-only fields can be selected and say why they cannot be edited. A value awman refuses is marked with an error on that field, and the editor stays open for you to correct it. The editor works down to small terminals; a footer says how many names need attention. See [Branch and worktree names](05-workflows.md#branch-and-worktree-names) for the rules, and [Configuration](07-configuration.md#branch-and-worktree-names) for the prefix and separator settings.

---

## The container window

Whenever awman launches a container to run a code agent, a **container window** appears overlaying the execution window. This window contains a full terminal emulator — all keyboard input, ANSI colour codes, cursor movement, and interactive TUI apps (like Claude Code's own UI) work exactly as they would in a real terminal.

Workflow [setup and teardown](05-workflows.md#container-execution-model) steps get the same window: each step's shell command runs in its own container, its output appears here live, and you can type into it if the command asks for input. The window closes when the command exits.

```
╭ 🔒 claude (containerized) ──── awman-12345-1 | 5.0% | 200MiB | 2m ╮
│                                                                   │
│  [agent output — full terminal emulation]                         │
│                                                                   │
╰───────────────────────────────────────────────────────────────────╯
  ctrl-m minimize  ·  ctrl-\ detach  ·  scroll ↕ history
```

The title bar shows the agent, how it is isolated, and the workflow step when one is running. On the right it shows the container name, live CPU usage, memory, and total runtime. Stats are polled from the container runtime every 3 seconds, starting once the window's own container has reported its name; until then the statistics are left blank rather than borrowed from another container.

### Window titles and colours

Every running agent window uses the same title and colour rules, maximized or minimized, whether it holds a chat, a prompt, an authoring command, a workflow step or an attached run.

**Title.** `🔒`, then the agent's configured name (a [custom agent](15-custom-agents.md) appears under its own name), then the isolation of the runtime it was launched on:

| Label | Runtime |
|---|---|
| `(containerized)` | `docker` or `apple` |
| `(microvm)` | `builtin` |

A session that uses the [ACP launch mode](03-agent-sessions.md#acp-launch-mode) also carries `[ACP]`. This says how awman talks to the agent, not how the agent is isolated, so it appears beside the isolation label: `🔒 claude (containerized) [ACP]`.

A workflow step's name follows the label: `— implement` in a maximized window, `[implement]` on a minimized bar. A setup or teardown window is titled with its phase and step description instead of an agent name, for example `🔒 [setup] Install dependencies (containerized)`.

During a [dynamic workflow](06-dynamic-workflows.md), the window and tab show `leader` while the agent designs the workflow, then `leader-repair-1`, `leader-repair-2`, and so on if it needs to correct the plan. Each attempt has its own status. Once the workflow starts, the tab shows the current step and its position in the workflow.

An attached window (`awman attach`, `awman squad attach`) shows the target's agent (or, for a workflow setup or teardown step, that step's title) and runtime, whatever your own configuration says. Attaching replaces the window the command opened with the target's window; no empty placeholder window stays behind.

When awman does not know which agent a window runs, it is titled `agent`; when it does not know the runtime, there is no isolation label. You can see this with a launch reported by an older awman daemon.

**Colour.** The window's border takes its colour from the status that agent [reports](#multi-tab-support); on a minimized bar, the text does too. ACP and ordinary sessions use the same colours.

| Colour | Reported status |
|---|---|
| Blue | Working |
| Green | Done or idle |
| Yellow | Blocked |
| Red | Error |
| Green | No report, including after the agent clears its status or before a new launch has reported |

**Indicators.** Silence and countdowns are shown separately and never change the window's colour:

| Indicator | Meaning |
|---|---|
| `⚠` before `🔒` | The agent does not report status and has produced no output for the [stuck timeout](#stuck-detection) |
| `Yolo in Ns`, beside the statistics | A countdown, such as a [yolo](03-agent-sessions.md#permission-modes) auto-advance, is running for this window |

The reported state, such as `◐ working` or `✓ done`, follows the title and takes priority in a narrow window: long names are shortened, and the right-hand side (countdown and statistics) is left off when it does not fit.

An attached window learns its status from the output replayed to it and from later reports, so it can stay green until the agent next reports.

### Keyboard and mouse

When the container window is visible and maximized, almost all keyboard input is forwarded to the agent:

| Key / Action | Effect |
|---|---|
| Type | Sent directly to the agent |
| **Esc** | Forwarded to the agent (`\x1b`) — for vim, fzf, REPLs, and other interactive programs |
| **Tab / Shift+Tab** | Forwarded to the agent |
| **Ctrl+M** | Toggle: minimize the container window (agent keeps running) |
| **Ctrl+\\** | Detach: leave the container view without sending anything to the agent |
| Mouse scroll | Sent to agent (if it has mouse tracking enabled), or scroll terminal scrollback (5 lines per tick) |
| Mouse drag | Select text (highlighted with inverted colours) — always under awman's control |
| **Ctrl+Y** | Copy the current selection to clipboard (ANSI stripped) |

> **Note on Ctrl+M:** `Ctrl+M` produces the same byte (`\r`) as carriage return in many terminals. awman intercepts Ctrl+M before it reaches the agent, so agents cannot receive a raw `\r` from this key combination. In practice this is not a problem — agents use Enter (which produces `\r\n` or `\n`) for line input, not Ctrl+M.

#### Mouse scroll behavior

awman forwards mouse scroll events to the agent when all of these conditions are true:
- The agent has enabled mouse tracking (via escape sequences like `CSI ? 1000 h`)
- You are viewing the live output (scrolled to the bottom)
- You are not holding **Shift**

This allows agents with scrollable components (file listings, diff panels, log viewers) to handle scroll events natively.

**Escape hatches for scrollback navigation:**

If an agent has mouse tracking enabled, you can still access awman's scrollback history in two ways:

1. **Shift+Scroll** — Always scrolls awman's scrollback, regardless of agent mouse tracking. Useful when you want to review earlier output while the agent's TUI has mouse-active components.
2. **Scroll up while in scrollback** — Once you scroll back (moving away from live output), ALL scroll events go to awman's scrollback until you scroll back to the bottom, which returns you to live mode and resumes forwarding to the agent.

This mirrors tmux's copy-mode behavior: scrolling enters historical view, reaching the bottom exits it.

**Text selection always under awman's control:**

Mouse click, drag, and drag-release events are never forwarded to the agent. They always perform awman's native text selection, ensuring you can always select and copy text from the container overlay, even when the agent has mouse tracking enabled.

Scrollback holds up to 10,000 lines by default (`tui.scrollbackLines` in [Configuration](07-configuration.md)). While scrolled, the window's bottom border shows `↑ scrollback (N / M lines)` where `N` is your current offset and `M` is the total depth.

awman always intercepts **Ctrl+Y**; with no active selection it does nothing, and the agent never receives it.

### Minimizing and restoring

Press **Ctrl+M** to cycle the container window between three states:

1. **Maximized** — container fills the screen
2. **Minimized** — container collapses to a status bar with one line of text
3. **Hidden** — container is not displayed (agent keeps running)

```
╭──────────────────────────────────────────────────────────────────────────────╮
│ 🔒 claude (containerized) | awman-12345-1 | 5.0% | 200MiB | 1m               │
╰──────────────────────────────────────────────────────────────────────────────╯
```

The bar has the same title and [colour](#window-titles-and-colours) as the maximized window.

When you cycle the container window, awman automatically resizes the running container's PTY to match the new display dimensions. This ensures interactive agents see the correct terminal size.

From the minimized or hidden state:

| Key | Effect |
|-----|--------|
| **Ctrl+M** | Cycle to the next state (minimized → hidden → maximized → minimized) |
| **↑ / ↓** | Scroll the execution window (behind the status bar) |
| **b / e** | Jump to beginning / end of execution window |
| **Esc** | Return focus to command box |

### Detaching from a container

While a container is maximized, almost every key you press is forwarded to the
agent — **including Ctrl+C**, which is what lets you interrupt an agent on
purpose. That makes Ctrl+C the wrong way to simply stop looking at a container:
it interrupts work you may want to leave running.

**Ctrl+\\** detaches instead. awman intercepts it before the forwarding path, so
not a byte reaches the agent:

- On an ordinary tab, the container window is minimized. The command keeps
  running, its status bar stays in view, and **Ctrl+M**
  brings the view back.
- On a tab that is **attached to** a running command or task (see [Attaching to a running workflow](05-workflows.md#attaching-to-a-running-workflow)), **Ctrl+\\** and **Ctrl+C** both end only your attachment, in every state: while a container is focused, a parallel slot is focused, the view is minimized, the run is between steps, or a yolo countdown or the Workflow Control Board is open. The viewer's dialogs close without being answered, nothing is typed into the agent, and nothing is cancelled. The status line confirms the detach. The run keeps going, and you can attach again straight away.

Detaching is separate from aborting. On a tab that owns a workflow run, stopping the workflow is a deliberate action (the cancel confirmation, or **Abort** on the Workflow Control Board). Attaching to a whole Squad run opens another view of its live task tab and offers the same authorized board actions. Use **a** on the board to explicitly abort. **Ctrl+C** and **Ctrl+\\** detach that view and return to the original tab. A read-only viewer can inspect a pending board or countdown, with workflow controls unavailable.

The hint bar above the command box shows `ctrl-\ detach` whenever keys are being
forwarded to a container.

### When the container exits

The container window closes and a summary bar appears:

```
╭──────────────────────────────────────────────────────────────────────╮
│ claude | awman-12345-1 | avg 4.2% | avg 210MiB | 1m 47s | exit 0      │
╰──────────────────────────────────────────────────────────────────────╯
```

This summary persists until a new container is launched.

The window closes the moment the container actually terminates, for any reason: the agent process exits or you quit it manually, awman kills it (for example when a [yolo countdown](03-agent-sessions.md#permission-modes) expires and auto-advances a workflow), or a workflow action replaces it. During a workflow this happens immediately — the dead container's window never lingers over the execution window between steps; you see the summary bar and the execution window behind it until the next step's container opens a fresh window.

The window does **not** close while the container is still alive: a stuck agent (no output) keeps its window open, and so does an agent with a yolo countdown running — only actual container death closes it.

---

## Parallel containers

Workflow steps that don't depend on each other can run at the same time, each in its own container — see [Parallel workflows](05-workflows.md#parallel-workflows) for how the engine decides what runs concurrently. When more than one container is running, the container window changes shape: one container is **focused** and shown maximized as usual, while each of the others renders as a **minimized status bar** underneath it — the same rounded strip a single container shows when minimized, stacked one per background container. The maximized window's title also names the workflow step its container is running.

```
╭ 🔒 claude (containerized) — implement ──── awman-impl-1 | 5.0% | 200MiB | 2m ╮
│                                                                              │
│  [focused container's output — full terminal emulation]                      │
│                                                                              │
╰──────────────────────────────────────────────────────────────────────────────╯
╭──────────────────────────────────────────────────────────────────────────────╮
│ 🔒 codex (containerized) [tests] — ◐ working | awman-tests-2 | 12.5% | 45s   │
╰──────────────────────────────────────────────────────────────────────────────╯
╭──────────────────────────────────────────────────────────────────────────────╮
│ ⚠ 🔒 claude (containerized) [docs] | Yolo in 42s | awman-docs-3 | 0.1% | 1m  │
╰──────────────────────────────────────────────────────────────────────────────╯
  Ctrl-S switch  ·  Ctrl-M toggle  ·  Ctrl-W workflow
```

Each minimized bar reads `🔒 agent (isolation) [step_name]`, then the reported state if there is one, then `container | cpu | mem | duration` — the same live stats the maximized title shows (abbreviated in the example). Every container in the group is polled independently and refreshes about every 3 seconds, whether it is focused or minimized; a container shows `... | ...` in place of CPU and memory for the moment between its launch and its first sample.

Each bar follows the [titles, colours and indicators](#window-titles-and-colours) of its own agent. In the example, the first bar is blue because `codex` reports `working`. The second is green because its agent does not report; `⚠` marks it as silent and `Yolo in 42s` shows its countdown.

The focused container never shows a bar of its own — its step name, container name, and live stats are already in the maximized window's title line. If the *focused* container is the one counting down, its countdown appears as the same modal dialog a single container shows (see [Auto-advance when stuck](05-workflows.md#auto-advance-when-stuck-yolo-mode)) instead of a minimized bar, since there's no bar for the focused container to show it in.

Only the focused container receives keyboard input; the others keep running in the background regardless of which one is focused.

### Switching containers — Ctrl-S

Press **Ctrl-S** to move focus to the next running container. The newly-focused container swaps into the maximized window and is resized to match the current terminal dimensions; the container it replaces drops into the minimized stack.

Ctrl-S only cycles focus when more than one container is currently running. With a single container, Ctrl-S has no special effect and is passed through to the container's PTY as usual (some programs use it for flow control).

A countdown never starts from an `idle` or `done` report seen before the agent has worked, so a freshly launched agent shows no countdown. When a workflow hands the window from a failed setup or teardown shell to its `on_failure` agent and back, each execution gets its own window and its own countdown state; an Esc from an earlier one cannot cancel the next.

**With a yolo countdown modal open:** the modal takes every keystroke, so the agent beneath receives no input; Esc cancels that agent's countdown only. Ctrl-S still rotates focus, exactly as it does otherwise — a modal on one container never blocks you from checking on its siblings. The modal closes when you rotate away; if the container you rotate back to is still counting down, its modal reopens automatically (the countdown itself is never paused or restarted by rotating focus, since each container's timer runs independently in the background — see [Stuck and yolo behavior, per container](05-workflows.md#stuck-and-yolo-behavior-per-container)).

### Ctrl-M with multiple containers

**Ctrl-M** cycles the container display exactly as it does for a single container, applied to the whole group:

- **Maximized** — the focused container fills the overlay; every other container is a status bar underneath.
- **Minimized** — the overlay closes and *every* container (the focused one included) collapses into the stack of status bars, leaving the execution window visible.
- **Hidden** — nothing is shown. The agents keep running — press **Ctrl-M** again to bring the group back into view.

To bring a background container to the front, press **Ctrl-S** until it's focused.

A single container is just the one-container case of the same display: Maximized shows its overlay, Minimized shows its single status bar. There is no separate single-container behavior.

---

## The Workflow Overview — Ctrl-O

While a workflow runs, the **Workflow Overview** sits between the container area and the status bar, showing one rounded box per stage of the workflow with arrows joining the stages. Each box carries the step's status glyph and colour, its name, and a top-border title: the resolved `agent/model` for a main step (when it overrides them), or `[setup]`/`[teardown]` for a setup or teardown step — which always get their own leading/trailing column rather than being grouped in with the main steps. See [Workflow Overview and step status](05-workflows.md#workflow-overview-and-step-status) for what each glyph and colour means.

The overview has two sizes. Press **Ctrl-O** (*o* for "overview") to minimize or maximize it. The status bar advertises whichever direction it can currently go — `ctrl-o maximize workflow overview` while it is minimized, `ctrl-o minimize workflow overview` while it is maximized.

**Ctrl-O and Ctrl-M are independent.** The Workflow Overview and the container window each have their own minimized/maximized state, and neither key touches the other's. You can maximize both at once, minimize both, or any combination — see [Sharing the screen with the container window](#sharing-the-screen-with-the-container-window) for how the two split the available rows.

### Minimized — the default

Every stage is a single box, so the overview is always 3 rows tall and leaves the rest of the screen to your agents. A stage with one step shows that step's normal box. A stage that fans out into parallel steps shows a step count instead:

```
╭─────────────────╮   ╭─────────────────╮   ╭─────────────────╮
│ ✓ plan          │ → │ ● 3 steps…      │ → │ ○ review        │
╰─────────────────╯   ╰─────────────────╯   ╰─────────────────╯
```

The summary box takes the colour of the group as a whole: red if any step failed, magenta while a step is being remediated, blue while any step is running, green once every step succeeded.

### Maximized — every step

Every step of every stage gets its own box, so you can see the whole fan-out at once:

```
╭─────────────────╮   ╭─claude/opus-4-8─╮   ╭─────────────────╮
│ ✓ plan          │ → │ ✓ impl-api      │ → │ ○ review        │
╰─────────────────╯   ╰─────────────────╯   ╰─────────────────╯
                      ╭─────────────────╮
                      │ ✓ impl-cli      │
                      ╰─────────────────╯
                      ╭─────────────────╮
                      │ ● impl-docs     │
                      ╰─────────────────╯
```

Finished steps are never rolled up into a summary — each keeps its own box, name, agent label, and colour for the whole run.

### Wide workflows scroll horizontally

When there are more stages than fit comfortably across the terminal, the overview scrolls sideways instead of squeezing every stage into an unreadably narrow column. A `‹` appears at the left edge when earlier stages are scrolled out of view, and a `›` at the right edge when later ones are. Each marker takes the colour of whatever is hidden behind it: red and bold if a hidden stage has failed, blue if a hidden stage is still running, or dark gray otherwise.

The overview automatically follows the currently running stage, scrolling to keep it in view as the workflow advances. Once you scroll by hand, awman stops following so you can look around. It starts following again when you reach the rightmost stages with the running stage in view, or when the whole workflow fits on screen.

Scroll with **Shift+←** / **Shift+→**, a horizontal mouse wheel, or the mouse wheel while holding **Shift**, anywhere over the overview — a plain wheel still scrolls an oversized parallel stage vertically. Horizontal scrolling is active only while the stages do not fit. When they fit, Shift+wheel scrolls vertically as usual. While they do not fit and no dialog is open, a hint such as `shift-←/→ scroll stages (1–5 of 14)` appears in the status bar next to the Ctrl-O hint, showing which stages are currently visible out of the total.

### Sharing the screen with the container window

A maximized Workflow Overview never puts the container window away, and maximizing a container never shrinks the overview back down. The two share the rows between the tab bar and the command box:

- **With no container window maximized**, the overview grows to fill everything between the tab bar and the command box. If there isn't room for both the overview and every container status bar, the overview wins and the bars are truncated to as many as fit.
- **With a container window maximized too**, the overview takes at most half of that space (never less than one box row) and the container PTY keeps the rest, so both stay readable.
- **Very large fan-outs scroll.** When a stage has more steps than the overview can show at its current height, the last box reads `+ N more…`; scroll the **mouse wheel** over the overview to reach the rest.

Press **Ctrl-M** to minimize the container if you want the overview to have the whole body, and **Ctrl-O** to minimize the overview back to its 3-row summary if you want the PTY to have it.

---

## Config dialog

Press **Ctrl+,** from anywhere in the TUI, or type `config show` in the command box, to open the config dialog: a modal covering 90% of the terminal for viewing and editing every configuration field.

```
╭──────────────────────────────── awman config ─────────────────────────────────╮
│  Field                              Global        Repo           Effective     │
│  agents.default                     claude                       claude        │
│  runtime.kind                       docker                       docker        │
│  tui.scrollbackLines                10000         5000           5000          │
│  ...                                                                           │
│  workflows.dynamic.agentsToModels                 2 agents ma…   2 agents ma…  │
│▶ workflows.dynamic.agentsToModels.…               claude-opus…   claude-opus…  │
│                                                                                 │
│  workflows.dynamic.agentsToModels.claude = claude-opus-4-8, claude-sonnet…    │
│                                                                                 │
│  comma-separated model names; save an empty value to remove                    │
│  ↑↓=row  PgUp/PgDn=page  ←→=col  Enter/e=edit  Ctrl+N=add global mapping  Esc  │
╰─────────────────────────────────────────────────────────────────────────────────╯
```

### Navigation and editing

| Key | Action |
|-----|--------|
| **↑ / ↓** | Move between rows |
| **PgUp / PgDn** | Jump ten rows at a time |
| **← / →** | Move between the editable columns (Global, Repo) |
| **Enter** or **e** | Start editing the selected field inline |
| **Enter** (while editing) | Save the new value to the focused scope's config file |
| **Esc** (while editing) | Cancel the edit without saving |
| **Ctrl+N** | Add a new agent→models mapping or guidance entry (see below) — the hint for it appears while an `agentsToModels` or `guidance` row is selected |
| **Esc** | Close the dialog |

While editing, the value is edited inline in its table cell with a visible `|` cursor; **← / →**, **Home / End**, **Backspace**, and **Delete** work as expected. Values longer than the cell scroll horizontally so the cursor never leaves view. Row navigation is frozen until you save or cancel.

A detail pane below the table always shows the full, untruncated value of the selected row's focused column — long values wrap across multiple lines there, and while editing it mirrors the complete edit buffer. Beneath it, a hint line shows the accepted value format for the field (e.g. `one of: claude, codex, …` for `agents.default`, `positive integer` for numeric fields, `comma-separated list` for list fields).

Each edit is validated and written immediately when you press **Enter** (surrounding whitespace is trimmed first). If the value is invalid (an unknown agent name, a non-numeric value for a numeric field, a malformed `agent::model` leader) or the config file cannot be written, nothing is saved: the dialog stays in edit mode with your input intact and shows the reason in red where the format hint normally appears, so you can correct the value instead of retyping it. Press **Esc** to abandon the rejected edit. After a successful save the table refreshes with the selected row preserved, so consecutive edits don't send you back to the top.

Editing targets the column the selection is on: the **Global** column writes the global config (`$AWMAN_HOME/config.json`, default `~/.awman/config.json`), the **Repo** column writes `GITROOT/.awman/config.json`. Scope-restricted fields snap automatically — starting an edit on the Global column of a repo-only field moves the edit to the Repo column with a status-bar note, and vice versa for global-only fields (like `runtime.kind`). Dynamic workflow settings can be edited in either column.

Fields marked read-only — such as map and object headers — are shown dimmed; pressing **Enter** on one shows `This field is read-only` in the status bar.

There are more fields than fit at once — the table scrolls automatically to keep the selected row visible as you move past the bottom or top of the visible window.

### Agent→model mappings (`workflows.dynamic.agentsToModels`)

The agent→model map for [dynamic workflows](06-dynamic-workflows.md) is fully manageable from the dialog:

- A summary row (`workflows.dynamic.agentsToModels`) always appears, showing how many agents are mapped (or `(none)`) in each scope.
- Each configured agent gets its own row (`workflows.dynamic.agentsToModels.<agentName>`) whose comma-separated model list is edited inline like any other field. Select the **Global** or **Repo** column to edit that scope; **Ctrl+N** adds a mapping to the selected scope. The dialog opens on the **Global** column, so press **→** first to add to this repo; the prompt and the hint bar both name the scope (`(global)` or `(repo)`).
- **Ctrl+N** adds a new mapping in two steps: type the agent name and press **Enter**, then type its comma-separated model list and press **Enter** again. **Esc** cancels at either step. Entering the name of an already-mapped agent jumps to that agent's existing row for editing instead of overwriting it.
- Saving an **empty** value on a per-agent row removes that agent's mapping (an agent cannot be mapped to zero models).

The same per-agent entries work on the command line: `awman config set workflows.dynamic.agentsToModels.claude "claude-opus-4-8, claude-sonnet-4-6"` or pass `--global` to edit global config.

### Developer guidance list (`workflows.dynamic.guidance`)

The [leader guidance list](06-dynamic-workflows.md#guidance) — project-specific instructions the leader agent must follow whenever it designs a dynamic workflow — is also fully manageable from the dialog:

- A summary row (`workflows.dynamic.guidance`) always appears, showing how many entries are configured in each scope (or `(none)`).
- Each entry gets its own row (`workflows.dynamic.guidance.<index>`) whose text is edited inline like any other field. Select the **Global** or **Repo** column to edit that scope.
- **Ctrl+N** appends a new entry to the selected scope in a single step: type the instruction text and press **Enter**. **Esc** cancels. Unlike `agentsToModels`, there's no key to type first — the index is assigned automatically as the next position in the selected list.
- Saving an **empty** value on an entry row removes it; the remaining entries shift down and re-index, and the row list refreshes to reflect the new indices.

The same per-entry edits work on the command line: `awman config set workflows.dynamic.guidance "Never spawn more than two agents in parallel."` (a list value; separate several entries with commas) or pass `--global` to edit global config.

---

## Multi-tab support

Press **Ctrl+T** to open a new tab. Each tab has its own working directory, execution window, and container session. Tabs run independently in the background when you switch away.

The directory chosen in the New Tab dialog does not have to be a Git
repository. For a non-Git directory, awman uses that directory as the tab's
working directory and starts `agents status --watch`; Git-backed tabs start `ready`.

If the tab cannot be opened — the path is not a directory, or its
`.awman/config.json` (or your global config) fails to parse — no tab is
created and a **could not open new tab** modal shows the error. Press
**Enter** or **Esc** to dismiss it.

When the daemon engine is at capacity, the new tab shows an **Engine capacity
reached** warning before its startup command runs. Both the engine limit and
the shared daemon limit default to **8** jobs. The warning shows current usage
and offers **i** to increase the full limits by one, save them globally, apply
them immediately, and continue; **w** to wait for a slot; or **c** / **Esc** to
cancel the command. Existing configured limits are respected. The same warning
appears when another command needs a slot while the engine is full.

If the limits are saved but cannot be applied to the running daemon (the reload fails, or another setting still keeps the limit lower), the command does not start. The tab reports that the capacity stays saved in your global config, names the file, and tells you to run `awman daemon api --raw POST /v1/config/reload` and then retry the command. Nothing is rolled back.

```
Ctrl+T          open a new tab (prompts for working directory)
Ctrl+A          switch to the previous tab
Ctrl+D          switch to the next tab
Ctrl+C, Ctrl+T  (multiple tabs open) close the current tab
```

The tab bar shows each tab's project name, current or last command, and an arrow (`➡`) on the active tab. The active tab's bottom border is suppressed so it visually opens into the content area. When the agent reports its program status, a glyph appears before the tab label:

| Glyph | Reported status | Tab colour |
|-------|-----------------|------------|
| `◐` | Working; includes reported progress when available, for example `◐ 42%`. | Blue |
| `?` | Blocked on a question. | Yellow |
| `🔒` | Blocked on permission or authentication. | Yellow |
| `✓` | Done. | Green |
| `✗` | Error. | Red |
| *(none)* | Idle. | Green |
| *(none)* | No status report. | Usual tab colour |

These indicators also appear when dynamic workflow leaders or agents creating
or editing specs, workflows, skills and agent definitions report their status.
When an agent repairs a failed step or merge, the tab and window show its
reports even with yolo off.

A yolo countdown overrides these tab colours; container windows keep their
status colour. A reporting agent is never marked
stuck: it does not turn yellow from silence or get the `⚠️` silence prefix.
An agent that does not report keeps the usual colours and the silence warning.

The container window title and minimized status bar use the same colours (see
[Window titles and colours](#window-titles-and-colours)) and show the reported
glyph and state, followed by the blocked kind (when present) and the agent's
message. For example, `🔒 blocked: permission — Allow this edit?`. The message
is displayed as plain text with invisible/control characters removed and is
shortened to fit. A quiet agent that continues to report `working` may show
`working · silent 12m`; this is informational and does not mark the tab stuck.

All tabs share one width: wide enough for the longest tab label (at least 20 columns), or, when that many tabs don't fit, the terminal width divided evenly between them (at least 12 columns each). Names that don't fit are truncated with `…` — at 20 columns that leaves 14 characters of the name.

### Tab colours

| Colour | Meaning |
|--------|---------|
| Grey | Idle or completed |
| Blue | Running (container window hidden, or no container) |
| Green | Running with a visible container window |
| Magenta | Showing a run in a remote (server-cloned) session, for example a squad run you attached to |
| Red | Exited with error |
| Yellow | Container silent past the stuck timeout (stuck warning) |
| Alternating Yellow / Magenta | Background yolo countdown in progress: the colour and the label (`⚠️ yolo in Ns` / `🤘 yolo in Ns`) alternate every second (see [Auto-advance when stuck](05-workflows.md#auto-advance-when-stuck-yolo-mode)) |

A remote session's magenta is a fixed,
kind-based colour: it takes priority over the execution-phase colours
above (grey/blue/green/red) but still yields to the yellow stuck warning and
the yolo countdown, since those are live signals about a run in progress.

To drive an awman API server on another machine, use the `awman remote`
commands; see [Remote mode](09-api-and-remote-mode.md#remote-mode).

### Squad

squad — your group of agents, working through the tasks you give them — appears in this same multi-tab TUI as a **pseudo-project**: the last entry of the [project strip](#the-project-strip), always shown, rather than a separate program. Select it with **Ctrl+P**, the arrow keys and **Enter**, or by clicking it. Repeated **Ctrl+P** cycles through your projects and skips Squad. You can also run `awman squad` with no subcommand from a terminal (with a TTY attached and no `-n`/`--json`); awman opens the TUI and selects Squad. The New Tab dialog has no route to Squad.

Squad's tabs are:

- **The dashboard** comes first, with `squad` on the border and `dashboard` inside. It is permanent and cannot be closed. Its command box is permanently inactive — it reads `Use ↑ ↓ ← → and Enter to navigate the squad dashboard · Ctrl-T new task` — because the task grid holds focus the whole time, so the arrows work immediately and **Esc** does nothing. **Ctrl-G** (the git sidebar) is a no-op here, since there is no repository to show.
- **One tab per task run in progress**, labelled with the task's name. While images build, the dashboard shows the image name and elapsed run time. The workflow tab opens in the background when the leader starts and closes by itself 30 seconds after the run ends. Its command box reads `This tab runs its own workflow; it takes no commands`. See [Squad task tabs](05-workflows.md#squad-task-tabs).

The tabs are held by the squad daemon, so every TUI connected to it shows the same task tabs, and a TUI started while a run is in progress restores its tab.

Press **Ctrl+T** on any Squad tab to start a new task, exactly like **n** on the dashboard. Outside Squad, **Ctrl+T** opens the New Tab dialog as usual, and **Ctrl-S** keeps its usual meanings (cycling parallel container slots, submitting multiline dialogs).

If the daemon isn't running or Squad is disabled when you select Squad, awman asks whether to enable Squad and start the daemon if necessary. Answer **n** or press **Esc** to return to the previous project.

The dashboard's task list is a grid of generously sized rounded cards rather than a
table. The task name is the card's title, and every value below it carries a
grey label: `Description`, `Last run` (when it last ran), `Outcome` (what that
run did — `workflow executed`, `not triggered`, `failed`, `interrupted`,
`canceled`, `running`, or `never run`), and `Next` (its next scheduled evaluation, which
reads `paused` for a paused task). The grid reflows when the terminal is
resized. Use **↑**, **↓**, **←**, and **→** to move among
cards; selection remains on the same task when the number of columns changes.

Press **Enter** to open a task's details: its workspace, mount scope,
interval, overlays, agent/model and timestamps. Press **h** (on a card or in
the modal) for the task's run history; **Enter** on a run shows it in full.
The modal's footer lists the available actions: **h** history,
**e** edit, **t** trigger, **c** cancel, **p** pause, **r** resume, **d**
delete, and **Esc** close. These actions apply to the task shown by the modal. **t**, **c**, **p**, and **d** open a
`[y]es / [n]o` confirmation before acting, whether pressed on a card or in the
modal.

Press **t** to evaluate a task now rather than waiting for its interval. It
changes nothing about the task's schedule — see
[Triggering a task now](12-squad.md#triggering-a-task-now).

Press **c** to cancel a task's run in progress: its agents are stopped and the
run is recorded as `canceled` — see
[Canceling a run in progress](12-squad.md#canceling-a-run-in-progress).

When a squad action fails, the reason appears in red in the hint bar directly
above the command box.

### Creating and editing Squad tasks

Press **n** on the dashboard (or **Ctrl+T** on any Squad tab) to create a
task. Press **e** on a task card or in its detail view to edit it. You can
also enter `squad add --interview` or `squad edit <task> --interview` in an
ordinary directory tab's command box. These open a sectioned editor with one
draft. You can visit and revisit sections in any order.

The overview has sections for task details and schedule, workspace, leader
and agent pool, overlays, prerequisite policy, and review and save. Select a
section to see its fields and the full value and help for the selected row.
On small terminals the content appears as a scrolling screen. The description
accepts multiple lines. See [Squad](12-squad.md#from-the-tui) for workspace,
defaults and conflict rules, and [Overlays](08-overlays.md) for overlay syntax.

| Key | Action |
|-----|--------|
| **↑ / ↓**, **PgUp / PgDn**, **Home / End** | Move through sections or fields; scroll the review |
| **Enter** | Open a section, edit a field, or act on a row |
| **Alt+PgUp / Alt+PgDn** | Scroll the inspector |
| **d** / **Delete** | Remove the selected overlay, agent or model |
| **Shift+↑ / Shift+↓** or **K / J** | Reorder overlays or models |
| **u** | Use the inherited agent, model or pool, or the default workspace |
| **z** | Restore the selected field to its original value, including the whole overlay list or pool |
| **Space** | Toggle mount scope when that row is selected |
| **r** | Review the draft; check again after a conflict or uncertain save |

In a single-line field, **Enter** accepts the input and **Esc** cancels it.
In the description, **Enter** starts a new line and **Ctrl+S** or
**Ctrl+Enter** accepts it. **Esc** cancels the input; if the description has
changed, confirm whether to discard that text or keep editing. You can paste
text, including multiple lines in the description, into an open field.
Use **Home / End** to move to the start or end of the text, and **Ctrl+← / Ctrl+→**
to move by word. In the description, **↑ / ↓** move through wrapped lines and
**PgUp / PgDn** move by a page.

Choose **Review and save** or press **r** to check the whole draft. The review
shows pending changes, field problems and any workspace confirmations. Press
**a** to answer a requested confirmation, then **y** or **n**. Correct any
problems and review again; **Enter** goes to the first problem when saving is
not available. When the draft is valid and changed, press **s** or **Enter**
to save the task definition. **Esc** during the optional prerequisite
questions returns to the editor with the previous policy intact.

**Esc** returns from a section or review to the overview. From the overview it
closes a clean draft; for unsaved changes it asks whether to discard. Press
**d** to discard, or **Esc**, **k** or **Enter** to keep editing. **Ctrl+C**
twice also discards a changed draft. When the editor is working, **Ctrl+C**
requests interruption of the command. Unsaved changes stay in the draft. If
the creation result is still unknown and the command has ended, the draft stays readable. Check
the dashboard for the task before creating another one. If the TUI's engine
becomes unavailable while you have unsaved changes, the editor stays open so
you can decide whether to discard the draft before quitting.

If the squad daemon needs a bearer key this session does not have, Squad does not
connect; a modal explains why and offers to mint a new key and restart the
daemon onto it. Accepting shows you the new key and its shell snippet — see
[Squad: Authenticating network clients](12-squad.md#authenticating-network-clients).

See [squad](12-squad.md) for what tasks are, the dashboard's key
bindings, and watching or attaching to a running task.

---

## Projects

A [project](01-concepts.md#projects) groups tabs that work on the same set of repositories. Until you create one, every tab belongs to the **Default** project and the TUI looks and behaves as described in the rest of this guide. Named projects are available on macOS and Linux.

### Ctrl+P

What **Ctrl+P** does depends on what you have:

| You have… | Ctrl+P |
|---|---|
| Only the Default project | Starts project selection with the highlight on **+ new project**; **Enter** opens the **New project** wizard |
| At least one named project | Starts project selection in the project strip |

awman takes Ctrl+P even while an agent's container window is maximized, so it never reaches the agent. It does nothing while another dialog is open.

### Creating a project

The centered wizard collects one thing per page. Press **Enter** to move on, **Shift+Tab** to go back, and **Esc** to cancel. Nothing is saved until you create the project on the last page.

1. **Name** — up to 64 characters, unique regardless of case. `Default` is reserved.
2. **Repository / working directory** — an absolute path (`~` is not expanded). It starts as the current tab's directory. When you add another repository, the field starts with the primary repository's parent directory.
3. **Slug** — the folder name the repository gets in containers (`/workspace/repos/<slug>`). The page shows the selected repository path and starts with a slug suggested from its last path element. You can edit it. Use lowercase letters, digits, `-`, `_` and `.`, starting with a letter or digit.
4. **Mount scope** — **Up**, **Down** or **Space** switches between:
   - **Directory** (the wizard's starting value): mount exactly the directory you chose. If it is a folder inside a repository, containers get no Git history for it.
   - **GitRoot**: mount the whole Git repository that contains the directory, including its parent folders up to the repository root. The preview shows the path that will be mounted.
5. **Repositories** — the list so far. **Up** / **Down** select, **a** adds another, **e** edits, **r** removes (one must remain), and **p** makes the selected one the primary.
6. **Setup** — use **Up**, **Down** or **Space** to choose whether config, Dockerfiles, agents and workflows come from the primary repository or the project folder. The choice and the files it covers are shown together; see [Choosing the setup source](07-configuration.md#choosing-the-setup-source). A checkmark marks the chosen option.
7. **Default agent** (project-owned setup only) — enter the agent to save as `agents.default` in the project's `config.json`, or leave it blank to inherit your global default.
8. **Preview** — awman checks everything and shows the project folder, the setup origin, the chosen default agent, each repository's host path and container path, and any missing setup files. It also checks every bound repository's config for policies that apply in either setup mode. Fix reported problems with **Shift+Tab**; **v** checks again, **PgUp** / **PgDn** scroll, and **Enter** creates the project once the check passes. If the primary repository lacks setup files, the preview suggests project-owned setup.

awman refuses repositories that overlap: the same directory twice, one inside another, two checkouts or worktrees of the same Git repository, or a submodule checkout. It also refuses any directory that is, contains or sits inside awman's own folders or a credential folder such as `~/.ssh` or `~/.aws` (so you cannot bind your home directory). Bind local directories only; remote URLs are not supported.

After creation the new project is selected and its first tab opens automatically. The success dialog then offers:

- **Enter** or **Esc** closes the wizard.

With project-owned setup, the dialog explains that you can run `ready --refresh`
in the project tab to have an agent build `Dockerfile.dev` for the combined repositories.

If the tab cannot open, the dialog keeps the error and **Enter** retries.

Creating a project never moves your existing tabs.

### The project strip

The project strip is always visible on the left. Its top centers `awman` beside the tab bar. Project squares start beside the execution window. **Default** comes first and groups tabs that don't belong to a named project. Each square shows a single initial, even when projects share the same initial. **Squad** stays pinned at the bottom, shown as `S` when compact and `squad` when expanded.

Press **Ctrl+P** to see full project names. The bar above the command box shows the **Ctrl+P** hint only when the tab is idle. You can still use **Ctrl+P** while a command runs.

- Cyan marks the active project (or Squad, when Squad is selected).
- `!` means a tab in that project is stuck or waiting for an answer, or the project itself cannot be used right now.

Press **Ctrl+P** to select. The strip expands to show full project names, with **default** in lowercase. The yellow highlight starts on the active project, a full-width **+ new project** row appears, and **squad** sits below it. A left click on a project, **+ new project** or Squad does the same as moving the highlight there and pressing **Enter**. The status line names the highlighted project, with any problem it has. Choosing a project or pressing **Esc** returns the strip to squares.

If your next input is **Ctrl+P** again, it advances to the next project. Keep pressing **Ctrl+P** to cycle through projects, wrapping back to Default and skipping both **+ new project** and Squad; reach Squad with the arrow keys. Pause for more than one second to switch to the highlighted project, or press **Enter** to switch immediately. The first Ctrl+P alone never switches automatically. Using arrows or any other key cancels cycling and keeps selection manual; mouse or paste input also cancels cycling.

| Key (while selecting) | Action |
|---|---|
| **Up** / **Down** | Move the highlight through the projects, the **+** and Squad. Nothing switches yet |
| **Enter** | Switch to the highlighted project (or show Squad) |
| **Ctrl+P** | Cycle if it was the next input after opening selection; otherwise confirm the highlighted project |
| **Enter** on **+** | Open the New project wizard |
| **Ctrl+E** | Open the highlighted project's overview without switching tabs (`Edit`, or `Review` when approval is needed) |
| **Ctrl+D** | Ask to delete the highlighted named project |
| **Esc** | Leave selection without switching |

Outside selection, the arrow keys do what they normally do.

The selection hint strip above the command box shows the actions available for
the highlighted project. Ctrl-E and Ctrl-D do nothing on Default, Squad, **+ New
Project**, or a project whose current state does not allow that action. On an
open project whose configuration is missing or cannot be read, the strip shows
**Ctrl-E Repair details**: Ctrl-E then shows why it is unavailable and, on the
owner's machine, which project folder failed to load, so you can repair or
restore its `config.json` (or press **x** in its empty view to close it). Outside
project selection, Ctrl-D keeps its usual meaning of switching to the next tab.

### Project overview and editor

Press **Ctrl-E** while a named project is highlighted to open its centered
overview without selecting that project. Choose **Project details**,
**Project settings**, or **Review and save** with **Up/Down** and **Enter**.
Changes in these sections stay in one draft; awman writes nothing until you
review and save the whole draft.

**Project details** shows a list of fields and bound repositories, with **PRIMARY**
and **NEW** badges. The adjacent panel explains the selected item and shows its full
location; on narrower terminals it appears below the list. Press **Enter** to edit
a field or open repository actions in that panel. **PgUp/PgDn** move five entries,
and **Home/End** jump to the first or last entry. Changes are marked as unsaved
until you return to **Review and save**.

| Section | Keys |
|---|---|
| Project details | **Enter** edits the name, adds a repository, toggles setup source, or opens repository settings. In repository settings, choose an action with **Up/Down** and **Enter**: make primary, change mount scope, or remove from the project. **m** changes mount scope; **p** makes primary; **r** or **Delete** removes a repository. **Esc** returns to overview. |
| Project settings | The config table shows only project-level settings, with the project draft, saved effective value, and source. **Enter** or **e** edits a value using the same formats as `config show`; the detail pane explains the setting, why it may not apply, and the expected format (**Alt+PgUp/PgDn** pages a long pane). **Ctrl+N** adds a member to a map such as `agentsToModels` or `agents.flags` (name, then value) or an entry to a list such as `guidance`; model and flag values take a comma list or a JSON array. **u** or **Delete** removes the entry or the project override so it inherits again. An asterisk marks a pending change. **Esc** cancels the input you are typing, or returns to overview. See [Editing project settings in the TUI](07-configuration.md#editing-project-settings-in-the-tui). |
| Review and save | Review pending changes, validation problems, and affected repositories. **Enter** or **s** saves when checks pass; **v** checks again; **r** reviews the kept draft against the latest revision after a conflict. **Esc** returns to overview. |
| Approval review | A project needing approval shows changes since approval, or explains that previous binding details are unavailable and lists all current repositories. Press **a** to approve. |
| Unsaved changes | **Esc** from the overview asks what to do. **d** discards and closes; **Esc**, **k**, or **Enter** keeps editing. |
| Delete confirmation | **Ctrl-D** opens a confirmation naming the project folder that will be removed and noting that repositories remain. **Cancel** is selected by default; use **Left/Right** or **Tab**, then **Enter**, or press **y** to delete. **Esc** or **n** cancels. |

You can edit a draft while a chat, workflow or setup refresh has the project
setup mounted for writing, but awman refuses to save it while that session is
running (`project_in_use`). Your draft is kept: when the session finishes, use
**v** in **Review and save** to check again, then save. An idle tab does not prevent recovery of a stale setup marker.
Builtin checks its sandbox catalog for previous project VMs. If cleanup cannot be
verified, the review shows the recovery reason rather than assuming a chat is active.

Pressing **Esc** while typing in Project settings cancels only that input; the
rest of the draft stays staged. One **Save** in **Review and save** writes every
staged detail and setting together, or none of them.

On a stale revision or validation problem, the editor keeps the entire draft,
including staged map members and list entries, shows the issues, and refreshes
the displayed baseline, including when another
save lands before your first check in **Review and save**; press **r** to
review the kept draft against it. Removing the primary repository leaves the
project with no primary until you choose another with **p**; awman never picks
one for you. In a terminal too short for the input box, the field being edited
is shown on one line with its name and value. An unapproved project
is read-only until you approve it; after approval, the editor reopens in
editable mode. **PgUp/PgDn** scroll long sections and dialogs.

### Tabs in a project

The tab bar shows only the selected project's tabs, and **Ctrl+A** / **Ctrl+D** cycle within it. Switching back to a project returns you to the tab you last used there. Tabs in other projects keep running, and their questions wait for you until you switch to them.

**Ctrl+T** in a named project opens a new tab straight away, with no dialog. Every tab gets all of the project's repositories and starts in its primary repository. A tab stays in its project; it cannot be moved. In Default, **Ctrl+T** asks for a working directory as usual.

Closing a project's last tab keeps the project in an empty state, which lists the keys you can use there. Switching away and back leaves it empty; awman never opens a tab for you. Press **Enter** or **Ctrl+T** to open one. An unavailable project stays visible with its reason; press **x** in its empty view to close it from this TUI instance.

awman remembers the selected project for the next time you start it in the same place, but it does not reopen tabs.

When a workflow or session in a project creates worktrees, one [names review](#reviewing-branch-and-worktree-names) covers every repository, and one editor edits any of them. Each repository gets the same suggested name, and the project's name is never part of it. The prefix and separators come from the primary repository's config (or the project's own with project-owned setup); sibling repositories' settings are not consulted. See [Precedence in a named project](07-configuration.md#precedence-in-a-named-project).

A project that [needs approval](07-configuration.md#editing-and-approving-a-project), or whose `config.json` is missing or unreadable, is marked `!` and cannot run until you fix it. If one of its repositories has moved or disappeared, new tabs and commands fail with an error naming it. awman never falls back to Default for a broken project.

The TUI can create, select, review, edit, approve and delete projects. See
[Managing projects](07-configuration.md#managing-projects) for command-line
options and approval details.

---

## Stuck detection

If a running container produces no output for longer than the stuck timeout (30 seconds by default; `agents.stuckTimeout` in [Configuration](07-configuration.md)), the tab turns yellow and the subcommand label gains a `⚠️` prefix (e.g. `⚠️ chat`). This silence rule applies when the agent is not reporting program status. An agent that reports `working` remains judged by its reports even if its output is quiet; the TUI may show the informational `working · silent …` note, but does not mark it stuck. A `done`, `blocked`, or `error` report likewise takes precedence over silence. The warning clears automatically when you:

- Switch to the yellow tab
- Press any key while the tab is active
- Scroll with the mouse wheel

**Active-tab suppression:** On the currently active tab, any keypress or mouse scroll also resets the stuck timer directly. If you are actively reading or scrolling through output, the tab will not turn yellow or show any stuck indicator — the timer only starts when both the container and the user have been idle for the full timeout. Background tabs are not affected by this; they use output time alone to determine stuck state.

A silent agent's window and minimized bar get a `⚠` prefix but keep their [colour](#window-titles-and-colours); the yellow warning colour applies to the tab.

For workflow tabs, awman goes further: the [workflow control board](05-workflows.md#workflow-control-board-tui-only) opens automatically so you can act without having to notice the yellow indicator. In yolo mode, background tabs show a live countdown directly in the tab bar instead of a dialog. See [Workflows](05-workflows.md) and [Permission modes](03-agent-sessions.md#permission-modes) for details.

---

## Reference: all keyboard shortcuts

### Global shortcuts (anywhere in TUI)

| Key | Action |
|-----|--------|
| **Ctrl+T** | Open a new tab (prompts for a working directory in Default; opens immediately in a [named project](#tabs-in-a-project)) |
| **Ctrl+A** | Switch to the previous tab (within the selected project) |
| **Ctrl+D** | Switch to the next tab (within the selected project) |
| **Ctrl+P** | [Projects](#projects): create the first named project, or select a project in the strip |
| **Ctrl+G** | Toggle Git Sidebar (live view of repository changes) |
| **Ctrl+Q** | Open the work queue panel when the TUI worker is enabled |
| **Ctrl+Shift+C** | Copy the workflow context host directory (only while the current tab has an active workflow context overlay) |
| **Ctrl+M** | Toggle container window between maximized, minimized, and hidden |
| **Ctrl+O** | Minimize / maximize the Workflow Overview (independent of Ctrl+M) |
| **Shift+← / Shift+→** | Scroll the Workflow Overview sideways (only while it doesn't fit at full width; mouse wheel and Shift+mouse wheel also scroll it) |
| **Ctrl+\\** | Detach from the container view, leaving every container running (see [Detaching](#detaching-from-a-container)) |
| **Ctrl+S** | Switch focus to the next running container (only when [multiple parallel containers](#parallel-containers) are running; otherwise passed to the container's PTY) |
| **Ctrl+W** | Open workflow control board (during steps, between steps, or at final review after agents exit) |
| **Ctrl+,** | Open the configuration dialog |
| **Ctrl+C** | Detach an attach viewer. Otherwise, open the quit or close-tab confirmation, or the workflow-cancel confirmation while a workflow runs (forwarded to the agent while a container is maximized). While a command is asking you a question, Ctrl+C stops that command instead; it never answers the question. Press **Esc** to dismiss a question. |

While the current tab is running a workflow with a [`context()` overlay](08-overlays.md), the bottom row shows that context's host directory after the CWD/worktree and the squad indicator, space permitting. **Ctrl+Shift+C** copies the full path even when the widget is shortened or hidden for lack of space.

### Command box

| Key | Action |
|-----|--------|
| **Enter** | Execute the typed command |
| **Ctrl+Enter** or **Shift+Enter** | Insert a newline in multi-line input |
| **Tab** / **Shift+Tab** | Cycle through autocomplete suggestions |
| **← / →** | Move cursor left / right; input scrolls horizontally if needed |
| **Ctrl+← / Ctrl+→** | Move cursor by word |
| **Home / End** | Jump to start / end of input |
| **Backspace / Delete** | Delete characters |
| **Ctrl+Backspace** | Delete the previous word |
| **↑** | Focus the execution window (for scrolling) |
| **Ctrl+Y** | Copy the execution-window selection |
| **q** | Open the quit confirmation (when the command box is empty and the tab is idle) |

### Execution window

| Key | Action |
|-----|--------|
| **↑ / ↓** | Scroll output line by line |
| **PageUp / PageDown** | Scroll output 20 lines |
| **b** | Jump to beginning of output |
| **e** | Jump to end (return to live view) |
| **l** | Toggle status log between collapsed and expanded view |
| **Ctrl+Y** | Copy the selected text |
| **Esc** | Return focus to command box |
| Mouse scroll | Scroll output at any time (focus not required) |

### Container window (when maximized)

| Key | Action |
|-----|--------|
| **Esc** | Forward `\x1b` to the agent (for vim, fzf, interactive CLIs) |
| **Tab / Shift+Tab** | Forward to the agent |
| Type | Forward input directly to the agent |
| **Ctrl+M** | Minimize the container window |
| **Ctrl+O** | Minimize / maximize the Workflow Overview (intercepted before the agent, like Ctrl+M) |
| **Shift+← / Shift+→** | Scroll the Workflow Overview sideways instead of forwarding to the agent (only while it doesn't fit at full width) |
| **Ctrl+\\** | Detach from the container view (intercepted before the agent — never reaches it) |
| **Ctrl+C** | Forwarded to the agent (interrupts it) |
| Mouse scroll | Forwarded to the agent if it tracks the mouse; otherwise scrolls scrollback (5 lines per tick) |
| Mouse drag | Select text in the terminal (highlighted with inverted colors) |
| **Ctrl+Y** | Copy selected text to clipboard (ANSI codes stripped) |

### Workflow control board

| Key | Action |
|-----|--------|
| **↑** | Restart current step (in a fresh container) |
| **←** | Cancel to previous step (rewind) |
| **→** | Next step: advance in a new container |
| **↓** | Next step: same container (reuse current container) |
| **Enter** | Finish the workflow (offered after the last step) |
| **r** | Retry a step that failed while its parallel group is still running (shown in red only when available) |
| **p** | Pause the workflow (offered mid-step) |
| **Ctrl+C** | Abort the workflow |
| **Esc** | Mid-step: dismiss, leaving the step running. Between steps or after a failure: pause |

An action that isn't available is greyed out with the reason, and its arrow does nothing. While a parallel group is running, **↑**, **←** and **→** act on the whole group and are labelled accordingly: restart the group or one agent, go back (cancelling the group), or move on (cancelling the group). Each asks a follow-up question first. See [the control board with multiple agents running](05-workflows.md#the-workflow-control-board-with-multiple-agents-running).

### Workflow Overview

| Key | Action |
|-----|--------|
| **Ctrl+O** | Minimize / maximize the Workflow Overview |
| **Shift+← / Shift+→** | Scroll the overview left / right (only while it doesn't fit at full width) |
| Mouse wheel (scroll up) | Scroll an oversized parallel stage upward (reveal hidden steps) |
| Mouse wheel (scroll down) | Scroll an oversized parallel stage downward |
| Horizontal mouse wheel, or mouse wheel + Shift | Scroll the overview left / right (only while it doesn't fit at full width) |

### Configuration dialog

| Key | Action |
|-----|--------|
| **↑ / ↓** | Navigate between config field rows |
| **PgUp / PgDn** | Jump ten rows at a time |
| **← / →** | Move between the two editable columns (Global, Repo) |
| **Enter** or **e** | Enter edit mode for the selected field |
| **Enter** (while editing) | Validate and write the value immediately to that scope's config file |
| **Ctrl+N** | Add an `agentsToModels` mapping or a `guidance` entry |
| **Esc** | Cancel edit without saving (edit mode) or close dialog (navigation mode) |

### Dialogs

| Context | Key | Action |
|---------|-----|--------|
| Quit confirmation | **Ctrl+C** | Confirm quit |
| Quit confirmation | **Esc** | Cancel |
| Close-tab dialog | **Ctrl+C** | Quit awman |
| Close-tab dialog | **Ctrl+T** | Close current tab only |
| Close-tab dialog | **Esc** | Cancel |
| Cancel-workflow confirmation | **y** | Kill the running container and stop the workflow (resumable) |
| Cancel-workflow confirmation | **n** or **Esc** | Keep running |
| Yolo countdown | **Esc** | Cancel the on-screen agent's countdown (it stays cancelled until that agent has worked and reports `done` again, even with identical text) |
| Yolo countdown | **Ctrl+W** | Cancel the on-screen agent's countdown and open the full control board |
| Yolo countdown | **Ctrl+S** | Switch to the next parallel agent; the dialog follows its countdown |
| Lightweight step-confirm | **Enter** | Advance to next step |
| Lightweight step-confirm | **Esc** | Pause workflow |
| Lightweight step-confirm | **Ctrl+W** | Open full control board |
| Names review | **Enter** / **n** / **Esc** | Accept the names / open the names editor / cancel |
| Names editor | **↑ ↓**, **Enter**, **d**, **Esc** | Move, edit and save a field, return to the review, discard an edit |

---

[← Concepts](01-concepts.md) · [Next: Agent Sessions →](03-agent-sessions.md)
