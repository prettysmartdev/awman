# Four-Layer Architecture — Quick Reference

**TL;DR**: awman is organized in four layers where lower layers never import from higher layers.

---

## The Layers

```
┌──────────────────────────────────────────┐
│ Layer 3: Frontend                        │  src/frontend/
│ CLI, TUI, API HTTP, squad HTTP           │
│ RULE: Presentation-only, no business logic
├──────────────────────────────────────────┤
│ Layer 2: Command                         │  src/command/
│ Dispatch, per-command business logic     │
│ RULE: All business logic lives here
├──────────────────────────────────────────┤
│ Layer 1: Engine                          │  src/engine/
│ ContainerRuntime, WorkflowEngine, etc.   │
│ RULE: Core primitives, real I/O
├──────────────────────────────────────────┤
│ Layer 0: Data                            │  src/data/
│ Session, config, persistence             │
│ RULE: Types, storage, file I/O
└──────────────────────────────────────────┘
```

---

## Import Rules

| Layer | Can Import From | Cannot Import From |
|-------|---|---|
| 0 (data) | `std`, external crates, `crate::data::*` | Layers 1, 2, 3 |
| 1 (engine) | Layer 0 + external crates, `crate::engine::*` | Layers 2, 3 |
| 2 (command) | Layers 0–1 + external crates, `crate::command::*` | Layer 3 |
| 3 (frontend) | Layers 0–2 + external crates, `crate::frontend::*` | None (top layer) |

Layer 3 may import Layer 0 data types and the frontend-facing traits/types
Layer 1 defines, but may not call engine behavior directly (no method call on
an `Engines` engine field from `src/frontend`); such calls go through a Layer 2
type (Tenet 1, D1).

**Check**: `make architecture-lint` (runs in CI)

---

## What Goes Where

### Layer 0: Data (`src/data/`)

**Revised after adversarial review (projects).** Layer 0 additionally owns private invocation
snapshot/lease storage, frozen configuration data and the shared prompt-data encoder. Engine/runtime
translation consumes a validated per-container view, including phase containers; it never imports
command-layer phase types. Layer 2 authorizes all project/context actions and seals admitted snapshots.
TUI/web share the completed daemon contract; neither chooses execution roots from UI selection.
- Session, SessionState, SessionManager
- Config (global, project, repo, task, env vars, flags, effective)
- Projects (`src/data/project/`): `ProjectId`, the `project` metadata section of
  `ConfigFile`, repository bindings, `SetupSource`/`SetupRoot`, the revision-checked
  `ProjectStore`, the metadata approval store, per-instance project state, the
  per-invocation `ProjectPin`, and the immutable `ResolvedProjectWorkspace` launch
  plan. These are plain data and file I/O: no Git, no authorization decisions, no
  containers.
- Workflow definitions, workflow state
- Worktree paths, overlay path resolution
- File I/O: reading/writing configs, SQLite, JSON
- `Prompt<D>` / `Choice<D>` (`src/data/prompt.rs`) — the shape of every
  interactive question: a title, body, keyed choices and a dismissal default.
  Layer 0 holds the shape (plain data, so a Layer 1 trait can name it); Layer
  2's `command::prompts` fills in the copy. A frontend maps a keypress or
  index to a `Choice`'s value and never builds a `D` from a string.
- **No business logic. No containers. No git. No network.**

### Layer 1: Engine (`src/engine/`)
- ContainerRuntime (container tier: Docker, Apple containers and the builtin
  microVM backend) and SandboxRuntime (sandbox tier: Docker Sandboxes). Tiers
  are defined by capability shape, not isolation technology: OCI images,
  ephemeral lifecycle and host mounts make a container-tier runtime; a
  persistent per-session VM with its own lifecycle makes a sandbox-tier one.
  `runtime.kind` is global-only and accepts `docker` (default), `apple`,
  `sbx` and `builtin`; `sbx` and `builtin` are experimental. Builtin is an
  experimental preview on macOS Apple Silicon and Linux x86_64 GNU/KVM, with
  Linux ARM64 still gated. Unsupported platforms fail without runtime
  substitution. `agent_runtime::detect_effective(&EffectiveConfig)` selects
  the configured runtime.
- Builtin settings scope: one process-wide runtime (state dir, embedded
  runtime, ambient `MSB_*` override check); per-launch settings (network,
  vCPUs, memory) are resolved from each `Session`'s `EffectiveConfig` and
  carried in `ResolvedContainerOptions` for a runtime with
  `Capabilities::per_launch_vm_settings`. `runtime.builtin.stateDir` is
  process-scoped with `runtime.kind`; other builtin launch settings are
  session-scoped. A repo state directory that differs from the process's is
  rejected at launch. Detection resolves only the
  process-wide part. A worktree session keeps the invoker's `builtin` block,
  default agent, env and global config (`Session::open_worktree_for`).
- `AgentImagePreparer` (builtin image preparation) — resolves an image's
  source once and, when `runtime.builtin.builder.enabled` and the source is a local
  Docker (Unix socket) or Apple store, may run a source-matched build before
  importing from that same source. It reaches host Docker/Apple builds only
  through `LocalImageBuilder` (build-time operations only; agent execution
  never leaves the builtin runtime). `BuildPolicy` decides which commands may
  build: `Ready`, `SessionSetup`, `ImportOnly`, `CheckOnly`.
  The builder is opt-in and builds only through a local Docker Engine selected
  by a Unix-socket `docker-local` source or Apple Containers selected by
  `apple-local`, then imports from that same source. Registry, archive, remote
  Docker and unconfigured sources cannot select a builder. `ImportOnly` and
  `CheckOnly` never build; `awman init` does not use the builtin builder.
- Agent-execution release contract: a runtime MUST drop the frontend (and the
  I/O sinks it handed out) no later than when `AgentExecution::wait()`
  resolves, when the `wait()` future is dropped, or when the execution is
  dropped. `agent_runtime::conformance` checks every runtime against it.
- WorkflowEngine (multi-step DAG execution)
- GitEngine (repos, worktrees, merges; owns diff summaries)
- OverlayEngine (container mounts, env vars)
- AuthEngine (TLS, API keys, credentials)
- SquadDaemonEngine (squad daemon bootstrap: store open/migrate, orphan-run
  reconciliation, scheduler spawn)
- SquadSupervisor (squad daemon lifecycle: ensure running, key state, health)
- `AgentRegistry` / `AgentDefinition` (`src/engine/agent/registry.rs`,
  `src/engine/agent/definition.rs`) with the first-party agent table
  (`src/engine/agent/first_party.rs`) — the only place in the engine that
  branches on agent name; custom agents convert `.awman/agents/<name>.toml`
  into the same `AgentDefinition`. The module-private `ContainerBackend`
  trait (`src/engine/container/backend.rs`) is the per-backend seam. Adding a
  built-in agent or a runtime backend is a table row or a backend impl, not a
  new `match agent.as_str()` arm scattered across the engine.
- `HostAgentPinger` (`src/engine/ready/host_agent.rs`) — the only type
  permitted to spawn an agent binary on the host (see
  `aspec/architecture/security.md`).
- Other current Layer 1 modules: `acp` owns ACP transport and session driving;
  `agent_output` translates structured agent streams; `aspec` fetches the
  canonical template; `credential_refresh` tracks live credential leases;
  `daemon` supervises daemon processes; `host_cli.rs` resolves container and
  sandbox CLI programs under test isolation; `image_prep` owns source-matched
  builds/imports; `issue` routes issue providers; `oci` acquires and verifies
  OCI images; `remote` owns shared HTTP transport and typed daemon clients;
  `context_prompt.rs` builds context-overlay prompts; `message.rs` defines
  engine messages and their sink; `step_status.rs` shares ready/init status;
  and `error.rs` defines Layer 1 errors. The general rule for every Layer 1
  module is to own reusable execution mechanics, with command policy in Layer
  2 and presentation in Layer 3.
- Project launches: `AgentEngine` turns a `ResolvedProjectWorkspace` carried in
  `AgentRunOptions` into a validated per-container launch view and then mounts (`/workspace/repos/<slug>`, `/awman/project`), the
  working directory, additional-directory arguments and the mandatory project
  section of the system prompt (`context_prompt.rs`), all from that same view, including actual step cwd and selected-agent setup paths. It
  re-checks every mount source against its authority before each runtime create
  and refuses a named-project session that arrives without a plan. Engines never
  load a project file, choose a primary, or look at UI selection.
- **Real systems (Docker, git, filesystem), no frontends.**

### Layer 2: Command (`src/command/`)
- Dispatch (router, command catalogue), `Startup` (Layer 4's one entry point
  into session + engine construction)
- `Engines::build` / `Engines::for_daemon` (the one engine-assembly path for
  the CLI/TUI host and for the API/squad daemons, respectively)
- `ApiServerRuntime` / `ApiSessionLifecycle` (API server bootstrap, worker
  pool, session close — not `src/frontend/api/`)
- `ResolvedFlags` (catalogue-owned flag defaults and `implies` resolution;
  commands read flags through this, never through hand-written defaults)
- `GatewayNeed` (catalogue attribute — `None`/`Running`/`IfRunning` — that
  tells `Dispatch` whether and how hard to resolve a squad daemon gateway
  before building a command)
- `CallerContext` (`src/command/dispatch/resolved.rs`) — which command path,
  frontend kind and local-user fact a command was built with; built once by
  `Dispatch`, not asked of the frontend per-call.
- `HeadlessDefaults` (`src/command/headless.rs`) — the named answer profiles
  (`::api()`, `::squad()`, `::cli()`) a command delegates to when no operator
  is attached, instead of each frontend answering its own `ask_*` inline.
- `CommandCatalogue` (`src/command/dispatch/catalogue/`) owns command and
  flag metadata. `dispatch/build.rs` is its constructor table: each runnable
  catalogue leaf points to a command-owned constructor, not command logic.
- `LaunchPolicy` (`src/command/commands/launch_policy.rs`) — the decisions a
  command makes before putting an agent in front of a user: which agent,
  stdio vs. ACP, which context directories, how the session's end is
  reported.
- `command::prompts` — the constructors that fill in a Layer 0 `Prompt<D>`'s
  titles, labels and hotkeys; the single place prompt copy is written.
- Per-command types: InitCommand, ChatCommand, ExecWorkflowCommand,
  SquadAttachCommand, etc.
- `command::project`: project create/validate/edit/approve/delete, per-binding
  authorization, pinning a session's project at the start of each invocation, and
  resolving the launch plan once in preflight. The instance layer owns project
  selection, session membership and the grouping projection that frontends render.
- All business logic (agent selection, defaults, error handling)
- Calls Layer 1 engines, reads/writes Layer 0
- Receives frontend traits to delegate user input
- Frontend ownership: a command owns its frontend for its whole lifetime and
  never reclaims it. Multi-phase commands (`ExecWorkflowCommand`) hold it
  behind a shared handle (`SharedWorkflowFrontend`) and pass clones of the
  handle to phases and runtimes; no `Arc::try_unwrap`.
- **All logic shared by the frontend modes.**

### Layer 3: Frontend (`src/frontend/`)
- CLI (`src/frontend/cli/`): clap-driven command-line presentation
- TUI (`src/frontend/tui/`): Ratatui-based interactive terminal presentation
- API (`src/frontend/api/`): HTTP router/bind/TLS only — bootstrap lives in `ApiServerRuntime` (L2)
- Squad (`src/frontend/squad/`): HTTP router/listener over bootstrapped handles;
  bootstrap lives in
  `SquadDaemonEngine` (L1) via L2's `SquadDaemonHandles`
- `render_helpers.rs`: shared frontend presentation helpers
- Projects: the TUI project strip and wizard and the web project strip are
  presentations of the Layer 2 projection and typed project operations. They hold
  no authoritative project data and do not share a keymap.
- **No business logic. Implement frontend traits. Call Dispatch.**

---

## Core Patterns

### Trait Delegation (downward communication)

Lower layers request input from higher layers via traits:

```rust
// Layer 1 accepts a trait from Layer 2/3
pub fn execute_container(
    instance: ContainerInstance,
    frontend: &dyn ContainerFrontend,  // Trait from higher layer
) -> Result<...>
```

### Builder Pattern (within a layer)

```rust
// Layer 1: ContainerRuntime builds containers with options
let instance = runtime
    .build()
    .with_option(ContainerOption::Image(...))
    .with_option(ContainerOption::Entrypoint(...))
    .build()?;
```

### Session as Anchor

Every operation starts with a `Session`:

```rust
// Layers all use Session to access config, state, repo context
pub async fn run_command(
    session: &mut Session,
    command: &str,
) -> Result<Outcome>
```

---

## Adding a New Feature

1. **Data** (Layer 0): Define new types/config fields
2. **Engine** (Layer 1): Implement runtime primitives if needed
3. **Command** (Layer 2): Implement business logic, add to Dispatch
4. **Frontend** (Layer 3): Implement frontend traits, wire CLI/TUI/API
5. **Test**: Layer 0 (hermetic), Layer 1 (real systems), Layer 2 (integration), Layer 3 (parity)

---

## Common Mistakes

❌ **Frontend implements business logic**  
→ Move to `src/command/`

❌ **A daemon frontend (API, squad) bootstraps itself: opens its own store,
resolves its own engines, owns its own session map**  
→ That bootstrap is Layer 2/1's job (`Startup`, `Engines::build`/`for_daemon`,
`ApiServerRuntime`, `SquadDaemonEngine`, `SessionManager`). The frontend
constructs the router/listener and hands it an already-bootstrapped runtime —
see WI 0113 F-02/F-03/F-05.

❌ **Layer 1 calls Layer 2 or 3**  
→ Use trait delegation (Layer 2/3 passes trait to Layer 1)

❌ **Dense `pub fn` with 10 parameters**  
→ Create a struct with a builder or options pattern

❌ **A command hands its frontend to a runtime, then tries to take it back
(`Arc::try_unwrap` + `panic!`)**  
→ Keep the frontend behind the shared handle for the command's lifetime and
hand out clones; the runtime drops its clone by the engine release contract.

❌ **Builtin per-launch settings (network, vCPUs, memory) resolved once per
process**  
→ Resolve them per launch from the session's `EffectiveConfig`.

❌ **Opening a session with an empty env snapshot in production**  
→ Pass the process's `EnvSnapshot` (a `SessionManager` carries it); an empty
snapshot silently ignores a relocated `AWMAN_CONFIG_HOME`.

❌ **Matching on a runtime's name (`runtime_name() == "builtin"`)**  
→ Branch on `capabilities()`.

❌ **Deriving a container path or prompt text for a named project from
`session.git_root()` or a `/workspace` literal**  
→ Take paths from the `ResolvedProjectWorkspace`; `/workspace` is the Default
project's mount only.

❌ **Resolving a project from whichever project is selected in a UI, or rebuilding
the launch plan in a retry, generated step or recovery**  
→ Use the invocation's pin and the plan resolved (and, for workflows, persisted)
at preflight.

❌ **Reading setup files (Dockerfiles, config, definitions, workflows, skills)
from the primary checkout unconditionally**  
→ Use `Session::setup_root()`; it is the project folder in project-owned mode.

❌ **Frontends have different commands**  
→ All commands come from `CommandCatalogue` (Layer 2)

---

## Validation

```bash
cargo build --release        # Single binary
make test                   # Unit and component contracts
make test-boundary          # Explicitly granted external services
make architecture-lint      # No upward imports
cargo clippy -- -D warnings # No warnings
```

---

## Example: Adding `awman foo` Command

```rust
// 1. Layer 0: Define data
pub struct FooConfig {
    pub enabled: bool,
}

// 2. Layer 1: Optional real-system code
// (skip if no containers/git/filesystem needed)

// 3. Layer 2: Business logic
pub struct FooCommand {
    session: Session,
    args: FooArgs,
}

impl FooCommand {
    pub async fn run_with_frontend(
        self,
        frontend: &dyn FooFrontend,
    ) -> Result<Outcome> {
        // Call Layer 1 engines via session
        // Use frontend trait to ask for user input
    }
}

impl Command for FooCommand {
    fn run_with_frontend(...) { ... }
}

// 4. Layer 2: Register in Dispatch
CommandCatalogue::register("foo", FooCommand::from_args)

// 5. Layer 3: Implement frontend trait
impl FooFrontend for CliApp {
    fn ask_user(...) -> Result<UserChoice> { ... }
}

impl FooFrontend for TuiApp {
    fn ask_user(...) -> Result<UserChoice> { ... }
}

impl FooFrontend for ApiApp {
    fn ask_user(...) -> Result<UserChoice> { ... }
}
```

All three frontends now support `foo` identically — because the logic is in Layer 2.

---

## Documentation

- **User guide**: `docs/architecture.md`
- **Full spec**: `aspec/architecture/2026-grand-architecture.md`
- **Design**: `aspec/architecture/design.md`
- **Security**: `aspec/architecture/security.md`

---

**Last Updated**: November 29, 2026
