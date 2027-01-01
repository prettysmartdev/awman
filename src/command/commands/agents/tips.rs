//! Tips shown in the `awman agents status` footer.
//!
//! Every interface shows these, so they name only commands, flags, config
//! and behavior, never interface keys. TUI key tips live in
//! `src/frontend/tui/tips.rs`.
//!
//! Reviewed and refreshed before every release (see the `release-prep`
//! skill). Check named commands and flags against the `CommandCatalogue`
//! during that review.

/// Tips shown at the bottom of the agents dashboard, grouped by topic. The tip
/// displayed on any given invocation is [`tip_for`] the run's [`tip_seed`].
pub const TIPS: &[&str] = &[
    // ── Getting started ──────────────────────────────────────────────────────
    "`awman init --agent codex` sets up the current Git repo for Codex.",
    "`awman init --aspec` also downloads the aspec spec templates into your project.",
    "`awman ready` checks your runtime and builds or imports the agent image if needed.",
    "`awman ready --build` forces an image rebuild even if one already exists.",
    "`awman ready --build --no-cache` rebuilds the agent image from scratch with no layer cache.",
    "`awman ready --refresh` runs the Dockerfile agent audit, which is skipped by default.",
    "`awman ready --json` prints a machine-readable readiness report for scripts and CI.",
    "`awman ready --prepare-only` prepares images without checking agent authentication.",
    "Run `awman` from any subdirectory of a Git repo — it locates the root automatically.",
    "Run `awman` with no arguments to open the TUI.",
    "If you mistype a command or subcommand, awman suggests the closest match.",
    "Choose Claude, Codex, OpenCode 1.x or 2.x, Cursor, Copilot, Cline, Antigravity or aw at setup.",
    "Pin a published default agent image by digest to share the same tools across your team.",
    // ── Agent sessions ───────────────────────────────────────────────────────
    "`awman chat` opens an interactive chat session with your configured agent.",
    "`awman chat --plan` selects planning mode and gives named projects read-only mounts.",
    "`awman chat --agent codex --model <model>` overrides the agent and model for one session.",
    "`awman exec prompt \"<text>\"` sends a one-shot prompt to the agent.",
    "`awman exec prompt --work-item github:42` uses a GitHub issue as the prompt.",
    "`awman exec prompt --work-item linear:ENG-123` uses a Linear issue as the prompt.",
    "`awman chat --yolo` or `awman chat --auto` selects a permission mode the agent supports.",
    "`awman chat --agent-flag=--verbose` passes an extra argument straight to the agent.",
    "`awman chat --set agents.launchMode=acp` uses ACP with a supported agent.",
    "`awman exec prompt --headless \"<text>\"` runs a prompt without an interactive terminal.",
    "`awman ready --agent aw` reviews a repository's aw manifest before you launch it.",
    "Antigravity sessions copy your saved theme and onboarding choices into private settings.",
    "If host settings exceed a limit, inspect sizes and retry without restarting your command.",
    "Use `agents.hostSettings.overrides.<agent>.exclude` to leave caches out of a session.",
    "Set `agents.hostSettings.maxBytes` and `agents.hostSettings.maxEntries` to limit settings copies.",
    "`awman chat --worktree <folder>` opens an existing worktree for another session.",
    "`awman agents profile list` shows profiles still closing after an interrupted run.",
    // ── Workflows ────────────────────────────────────────────────────────────
    "`awman exec workflow <file>` (or `awman exec wf`) runs a multi-step workflow.",
    "`awman exec workflow <file> --work-item 0042` fills workflow templates from a work item.",
    "`awman exec workflow <file> --work-item owner/repo#42` runs a workflow against a GitHub issue.",
    "`awman exec workflow --dynamic --work-item 0042` lets a leader agent design the workflow.",
    "`awman exec workflow <file> --worktree` runs in an isolated Git worktree.",
    "Review branch names and worktree paths for every repository before a workflow creates them.",
    "`awman config set worktree.naming.prefix team` starts new branch names with `team/` by default.",
    "Use `worktree.naming.prefixSeparator` and `worktree.naming.partSeparator` to change separators.",
    "`awman exec workflow <file> --yolo` implies a worktree, as does `--auto`.",
    "`awman config set workflows.maxConcurrentSteps 2` caps parallel workflow steps.",
    "`awman exec workflow <file> --check-prerequisites` reports what setup and teardown steps need.",
    "`awman exec workflow <file> --on-existing-worktree resume` skips the existing-worktree question.",
    "`awman exec workflow <file> --on-merge-failure agent` has an agent fix a failed merge-back.",
    "Workflow files can be TOML or YAML, with optional setup and teardown phases.",
    "Project workflow entries use `repo` for the working directory and `repos` to limit access.",
    "`awman exec prompt --work-item repo:web:local:42` selects item 42 in the web repository.",
    "`awman new workflow` asks for a title and summary, then an agent authors the workflow.",
    "`awman new workflow --global` saves the workflow to `~/.awman/workflows/` for every repo.",
    // ── Specs and skills ─────────────────────────────────────────────────────
    "`awman new spec` creates a work item from `aspec/work-items/0000-template.md`.",
    "`awman new spec --work-item github:42` turns a GitHub issue into a work item spec.",
    "`awman edit spec 0042 --amend` updates a completed work item to match what was actually built.",
    "`awman new skill --global` creates a skill you can share across repositories.",
    "`awman new skill --pull github.com/obra/superpowers` pulls a published skills library.",
    "`awman new skill --pull-all` refreshes every skills library you've pulled.",
    "`awman new skill --pull builtin` pulls awman's own skills, like `create-custom-agent`.",
    "`awman new agent <name>` launches an agent to author a custom definition in `.awman/agents/`.",
    "Start with `awman new agent crush --from crush` or `awman new agent maki --from maki`.",
    "`awman new agent pi --from pi` starts a custom agent definition from the Pi example.",
    "Use `settings.host_paths` to copy only the files and folders a custom agent needs.",
    "List the skill folders your agent scans in `settings.repo_skill_discovery` for clearer warnings.",
    "Check the skill collision warning for all shared names and which copy wins for each.",
    "`awman edit workflow <name>` lets an agent update an existing workflow.",
    "`awman edit skill <name>` lets an agent revise an existing skill.",
    "`awman edit agent <name>` lets an agent revise a custom agent definition.",
    // ── Projects ─────────────────────────────────────────────────────────────
    "Use `awman project list` to find a project, then `awman chat --project <name>` to work in it.",
    "`awman project show <name>` shows a project's repositories and setup source.",
    "`awman project edit <name> --name <new-name>` renames a project without changing its identity.",
    "`awman project setup --audit` adapts project-owned setup from a named-project tab.",
    "Set `skills.setupDir` to choose a project's skill folder in its primary repository.",
    "Add `<name>/SKILL.md` to the project's setup skill folder to deliver it on the next launch.",
    "Keep `settings.skills_dir` separate from or inside `settings.host_dir` to keep settings writable.",
    "A global agent can use its companion Dockerfile even in a project with its own setup.",
    "The `context(project)` overlay shares notes across a named project's repositories.",
    "Set `projects = false` under `[workspace]` to keep a custom agent out of named projects.",
    // ── Overlays ─────────────────────────────────────────────────────────────
    "`awman chat --overlay \"dir(~/notes:/mnt/notes:ro)\"` mounts notes read-only.",
    "The `ssh()` overlay gives the agent your SSH keys so it can push to remotes.",
    "The `env(GITHUB_TOKEN)` overlay passes one host environment variable into the agent.",
    "The `skill(*)` overlay makes your global awman skills available to the agent.",
    "A workflow can request `docker()`, but only you can grant host Docker access.",
    // ── Monitoring and cleanup ───────────────────────────────────────────────
    "`awman agents status` prints a one-shot summary of every running code agent.",
    "`awman agents status --watch` keeps the dashboard refreshing until you stop it.",
    "`awman agents ls -a` includes stopped agents eligible for cleanup.",
    "`awman agents ls -q` prints only agent IDs, handy for scripting.",
    "`awman agents detail <id>` accepts a unique ID prefix to show one agent in depth.",
    "`awman attach <term-id>` connects to an agent's terminal; detaching never stops the agent.",
    "`awman attach <term-id>` replays recent output so you can catch up after reconnecting.",
    "`awman agents rm <id> -y` stops and removes an agent without a prompt.",
    "`awman clean` reviews unused awman data across installed runtimes before asking to remove it.",
    "`awman clean --dry-run` shows what would be removed without deleting anything.",
    "`awman clean --dry-run --squad-env` also previews the saved squad environment entry.",
    "`awman clean -y` skips the confirmation prompt, which is handy in cron jobs.",
    // ── Configuration ────────────────────────────────────────────────────────
    "Per-repo config lives at `<git-root>/.awman/config.json`.",
    "Set global defaults in `~/.awman/config.json`.",
    "`awman config show` lists every setting at global and repo level.",
    "`awman config get <field>` shows a setting's global, repo and effective values.",
    "`awman config set <field> <value> --global` writes to global instead of repo config.",
    "`awman config set <key> <value>` writes the file the key belongs in and prints its path.",
    "`awman config unset <key>` removes a stored setting, such as an old work server link.",
    "Use `awman chat --set key=value` to override a setting for one run.",
    "Workspace exclusion settings are accepted, but applicable rules currently block every runtime.",
    // ── Runtimes and security ────────────────────────────────────────────────
    "For writable Git checkouts, choose Docker, Apple Containers or builtin microVMs.",
    "Manage worktrees and run `git gc` on the host so Git can update shared metadata.",
    "`awman config set runtime.kind apple --global` switches to Apple Containers.",
    "If Git blocks a workflow update, check for another writer before removing a stale `index.lock`.",
    "The experimental `builtin` runtime runs microVMs on Apple Silicon and Linux x86_64 with KVM.",
    "Set `runtime.builtin.network.mode` to `public`, `allowlist` or `none` for builtin microVMs.",
    "In Default, `awman ready --refresh --overlay 'docker()'` grants the audit host Docker access.",
    "`awman chat --overlay 'docker()'` lets the agent modify files outside its workspace.",
    "Use `network.hostPorts` for host services; only builtin enforces the port allowlist.",
    // ── Squad ────────────────────────────────────────────────────────────────
    "`awman squad` opens your squad's dashboard; `awman squad --headless` prints its status.",
    "`awman squad add --interview` walks you through creating a task for your squad.",
    "`awman squad edit <task>` lets you update a task's workspace, schedule and run policies.",
    "`awman squad trigger <task>` evaluates a task now, ignoring its schedule.",
    "`awman squad attach <task>` attaches to the agent running a squad task.",
    "Squad run history shows image builds, the task verdict and saved workflow steps.",
    "Directory squad tasks keep editable image recipes in their task-owned workspace.",
    "`awman squad pause <task>` and `awman squad resume <task>` toggle a task's schedule.",
    "`awman squad env --push` re-sends env() values to the daemon after rotating a token.",
    "`awman daemon logs -f` follows the awman daemon log.",
    "`awman daemon stop` waits for accepted work to finish before stopping the daemon.",
    // ── API and remote ───────────────────────────────────────────────────────
    "`awman daemon start --background` runs the awman daemon as a background service.",
    "`awman daemon status` shows the daemon's features, listeners and running jobs.",
    "After a daemon restart, interrupted workflows resume saved steps once leftover agents are gone.",
    "Use the local-owner API to snapshot a remote session and start another session from that snapshot.",
    "Use an owner lease in the local API to stop work when its owner stops renewing it.",
    "`awman daemon api --raw POST /v1/config/reload` applies saved config to the running daemon.",
    "Use `awman link https://work.example.com` to connect to a work server by URL.",
    "`awman queue` lists work items offered by your linked work servers.",
    "`awman queue pick` claims a queued work item and runs it here.",
    "`awman config set daemon.features.worker.enabled true` turns on the worker API live.",
    "`awman config set daemon.features.engine.enabled true` keeps the TUI engine running.",
    "`awman remote exec workflow <file> --follow` runs a workflow on a remote awman host.",
    "`awman remote exec prompt <text>` sends a one-shot prompt to a remote awman host.",
    "Set `remote.default` so `awman remote` commands need no `--remote <target>`.",
    "`daemon.features.worker.push.workDirs.roots` lets API sessions use any repo cloned under one.",
];

/// A seed for one run's tip: the current unix second. Seconds (not nanos)
/// are used because nanosecond timers on common platforms are often multiples
/// of `TIPS.len()`, defeating variance. Published with the overview so a
/// frontend with its own tips can draw from the combined list.
pub fn tip_seed() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

/// The core tip `seed` selects.
pub fn tip_for(seed: u64) -> &'static str {
    TIPS[(seed % TIPS.len() as u64) as usize]
}
