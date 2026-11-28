//! Tips shown in the `awman agents status` footer.
//!
//! Reviewed and refreshed before every release (see the `release-prep`
//! skill). Check named commands and flags against the `CommandCatalogue`
//! during that review.

/// Tips shown at the bottom of the agents dashboard, grouped by topic. The tip
/// displayed on any given invocation is selected by [`select_random_tip`]
/// using the current unix-second as a seed.
pub const TIPS: &[&str] = &[
    // ── Getting started ──────────────────────────────────────────────────────
    "`awman init` sets up the current Git repo; add `--agent codex` to pick a different agent.",
    "`awman init --aspec` also downloads the aspec spec templates into your project.",
    "`awman ready` checks your runtime and builds or imports the agent image if needed.",
    "`awman ready --build` forces an image rebuild even if one already exists.",
    "`awman ready --build --no-cache` rebuilds the agent image from scratch with no layer cache.",
    "`awman ready --refresh` runs the Dockerfile agent audit, which is skipped by default.",
    "`awman ready --json` prints a machine-readable readiness report for scripts and CI.",
    "`awman ready --prepare-only` prepares images without checking agent authentication.",
    "Run `awman` from any subdirectory of a Git repo — it locates the root automatically.",
    "Run `awman` with no arguments to open the TUI; add a subcommand to run it once and exit.",
    "Built-in agents include Claude, Codex, OpenCode 1.x and 2.x, Cursor, Copilot and Cline.",
    // ── Agent sessions ───────────────────────────────────────────────────────
    "`awman chat` opens an interactive chat session with your configured agent.",
    "`awman chat --plan` starts the agent in read-only plan mode.",
    "`awman chat --agent codex --model <model>` overrides the agent and model for one session.",
    "`awman exec prompt \"<text>\"` sends a one-shot prompt to the agent.",
    "`awman exec prompt --work-item github:42` uses a GitHub issue as the prompt.",
    "`--yolo` enables fully autonomous mode; `--auto` enables auto permission mode.",
    "`--agent-flag=--verbose` passes an extra argument straight to the agent command.",
    "`--set agents.launchMode=acp` launches the agent over ACP instead of a raw terminal.",
    "`-n` (`--headless`) runs the agent in print mode instead of an interactive session.",
    // ── Workflows ────────────────────────────────────────────────────────────
    "`awman exec workflow <file>` (or `awman exec wf`) runs a multi-step workflow.",
    "`awman exec workflow <file> --work-item 0042` fills workflow templates from a work item.",
    "`awman exec workflow <file> --work-item owner/repo#42` runs a workflow against a GitHub issue.",
    "`awman exec workflow --dynamic --work-item 0042` lets a leader agent design the workflow.",
    "`awman exec workflow <file> --worktree` runs in an isolated Git worktree.",
    "`--yolo` and `--auto` on a workflow imply `--worktree`, keeping your checkout untouched.",
    "`--set workflows.maxConcurrentSteps=2` caps how many workflow steps run in parallel.",
    "`awman exec workflow <file> --check-prerequisites` reports what setup and teardown steps need.",
    "`awman exec workflow <file> --on-existing-worktree resume` skips the existing-worktree question.",
    "`awman exec workflow <file> --on-merge-failure agent` has an agent fix a failed merge-back.",
    "Workflow files can be TOML or YAML, with optional setup and teardown phases.",
    "`awman new workflow` asks for a title and summary, then an agent authors the workflow.",
    "`awman new workflow --global` saves the workflow to `~/.awman/workflows/` for every repo.",
    "Press Ctrl+W during a workflow to open the workflow control board.",
    "Press Ctrl+O to minimize or maximize the workflow overview.",
    "Use Shift+← / Shift+→ to scroll workflow stages that don't fit on screen.",
    // ── Specs and skills ─────────────────────────────────────────────────────
    "`awman new spec` creates a work item from `aspec/work-items/0000-template.md`.",
    "`awman new spec --work-item github:42` turns a GitHub issue into a work item spec.",
    "`awman edit spec 0042 --amend` updates a completed work item to match what was actually built.",
    "`awman new skill` creates a skill; add `--global` to share it with every repo.",
    "`awman new skill --pull github.com/obra/superpowers` pulls a published skills library.",
    "`awman new skill --pull-all` refreshes every skills library you've pulled.",
    "`awman new skill --pull builtin` pulls awman's own skills, like `create-custom-agent`.",
    "`awman new agent <name>` launches an agent to author a custom definition in `.awman/agents/`.",
    "`awman new agent crush --from crush` restores `crush` as a custom agent; `maki` works too.",
    "`awman edit workflow <name>` lets an agent update an existing workflow.",
    "`awman edit skill <name>` lets an agent revise an existing skill.",
    "`awman edit agent <name>` lets an agent revise a custom agent definition.",
    // ── Overlays ─────────────────────────────────────────────────────────────
    "`--overlay \"dir(~/notes:/mnt/notes:ro)\"` mounts a host directory into the agent read-only.",
    "The `ssh()` overlay gives the agent your SSH keys so it can push to remotes.",
    "The `env(GITHUB_TOKEN)` overlay passes one host environment variable into the agent.",
    "The `skill(*)` overlay makes your global awman skills available to the agent.",
    "Overlays from config, `AWMAN_OVERLAYS`, `--overlay` flags and workflow steps all combine.",
    // ── Monitoring and cleanup ───────────────────────────────────────────────
    "`awman agents status` prints a one-shot summary of every running code agent.",
    "`awman agents status --watch` keeps the dashboard refreshing. Press Ctrl-C to stop.",
    "`awman agents ls` (or `ps`) lists running agents; add `-a` to include stopped ones.",
    "`awman agents ls -q` prints only agent IDs, handy for scripting.",
    "`awman agents detail <id>` (or `inspect`) shows one agent in depth; an ID prefix works too.",
    "`awman attach <term-id>` connects to an agent's terminal; detaching never stops the agent.",
    "`awman attach <term-id>` replays recent output so you can catch up after reconnecting.",
    "`awman agents rm <id>` (or `kill`) stops and removes an agent; `-y` skips the prompt.",
    "`awman clean` removes stopped agents, finished workflow data and dangling images.",
    "`awman clean --dry-run` shows what would be removed without deleting anything.",
    "`awman clean -y` skips the confirmation prompt, which is handy in cron jobs.",
    "A yellow tab or container bar means the agent has been silent for over 30 seconds.",
    // ── TUI ──────────────────────────────────────────────────────────────────
    "Press Ctrl+T in the TUI to open a new tab with its own working directory.",
    "Use Ctrl+A and Ctrl+D to switch between tabs in the TUI.",
    "Press Ctrl+M to cycle the container window through maximized, minimized and hidden.",
    "Press Ctrl+Q to open the work queue panel when `tui.worker.enabled` is on.",
    "Press Ctrl+\\ to detach from a container view without sending anything to the agent.",
    "Press Ctrl+S to move focus to the next running container when several are running.",
    "Press Ctrl+G to toggle the Git sidebar with live staged and unstaged changes.",
    "Press Ctrl+, anywhere in the TUI to open the config editor.",
    "Click and drag to select output, then press Ctrl+Y to copy it.",
    "Press the Up arrow in the command box to focus the execution window.",
    "In the execution window, press `b` / `e` to jump to the beginning / end of output.",
    "In the execution window, press `l` to expand or collapse awman's status log.",
    "Press Tab in the command box to cycle through command and flag suggestions.",
    "Mistyped a command? awman suggests the closest match, subcommands included.",
    "Press `q` in an empty command box to quit, or Ctrl+C to open the quit dialog.",
    "In the New Tab dialog (Ctrl+T), press Ctrl+S to open a squad tab.",
    // ── Configuration ────────────────────────────────────────────────────────
    "Per-repo config lives at `<git-root>/.awman/config.json`.",
    "Global config lives at `~/.awman/config.json`; repo values override it.",
    "`awman config show` lists every setting at global and repo level.",
    "`awman config get <field>` shows a setting's global, repo and effective values.",
    "`awman config set <field> <value> --global` writes to global instead of repo config.",
    "`awman config set <key> <value>` writes the file the key belongs in and prints its path.",
    "`awman config unset <key>` removes a stored setting, such as an old work server link.",
    "`--set key=value` overrides any config key for one run; `awman config show` lists them.",
    // ── Runtimes and security ────────────────────────────────────────────────
    "Agent tasks run inside Docker, Apple Containers, Docker Sandboxes or builtin microVMs.",
    "`awman config set runtime.kind apple --global` switches to Apple Containers.",
    "`awman config set runtime.kind sbx --global` selects experimental Docker Sandboxes.",
    "On Apple Silicon Macs, the experimental `builtin` runtime runs each agent in a microVM.",
    "The builtin runtime's `network` setting can be `public`, `allowlist` or `none`.",
    "awman mounts only your confirmed workspace; overlays can grant other paths explicitly.",
    "`--allow-docker` mounts the host Docker socket into the agent; use it only when needed.",
    // ── Squad ────────────────────────────────────────────────────────────────
    "Your squad is a group of agents that work on scheduled tasks for you: try `awman squad`.",
    "`awman squad add --name triage --interval 6h` creates a task your squad evaluates every 6 hours.",
    "`awman squad trigger <task>` evaluates a task now, ignoring its schedule.",
    "`awman squad attach <task>` attaches to the agent running a squad task.",
    "Press `a` on a squad task card to follow its current run across workflow steps.",
    "Squad run history shows image builds, the task verdict and saved workflow steps.",
    "Directory squad tasks keep editable image recipes in their task-owned workspace.",
    "`awman squad pause <task>` and `awman squad resume <task>` toggle a task's schedule.",
    "`awman squad env --push` re-sends env() values to the daemon after rotating a token.",
    "`awman daemon logs -f` follows the awman daemon log.",
    "`awman daemon stop` waits for accepted work to finish before stopping the daemon.",
    // ── API and remote ───────────────────────────────────────────────────────
    "`awman daemon start --background` runs the awman daemon as a background service.",
    "`awman daemon status` shows the daemon's features, listeners and running jobs.",
    "`awman link https://work.example.com` connects this machine to a work server.",
    "`awman queue` lists work items offered by your linked work servers.",
    "`awman queue pick` claims a queued work item and runs it here.",
    "`awman config set daemon.features.worker.enabled true` turns on the worker API live.",
    "`awman config set daemon.features.engine.enabled true` keeps the TUI engine running.",
    "`awman remote exec workflow <file> --follow` runs a workflow on a remote awman host.",
    "`awman remote exec prompt <text>` sends a one-shot prompt to a remote awman host.",
    "Set `remote.default` so `awman remote` commands need no `--remote <target>`.",
    "`daemon.features.worker.push.workDirs.roots` lets API sessions use any repo cloned under one.",
];

/// Select a tip using the current unix-second as a seed. Seconds (not nanos)
/// are used because nanosecond timers on common platforms are often multiples
/// of `TIPS.len()`, defeating variance.
pub fn select_random_tip() -> &'static str {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    TIPS[(secs % TIPS.len() as u64) as usize]
}
