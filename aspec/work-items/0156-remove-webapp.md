# Work Item: Task

Title: Remove the experimental web app and its browser-only daemon plumbing
Issue: #156

## Summary:

- Remove the experimental (prerelease) web app and the daemon plumbing that
  exists only to serve it, to keep the core project smaller and quicker to
  change.
- The daemon stays. Its **worker**, **squad** and **engine** features (the
  engine backs the TUI thin client and `awman remote`), named network
  listeners for worker push, `/v1/terminals` (`awman attach`) and the engine
  frontend socket all stay. Only the browser layer goes.
- About 36k lines of TypeScript (`web/`, 236 files) and about 7.8k lines of Rust
  are deleted outright, plus the browser branches in shared auth, listener and
  admission code.
- Supersedes WI 0159 (Webapp v0) and WI 0160 (Webapp UX and liquid glass).
  Their follow-up WI 0161 is obsolete as well.

## User Stories

### User Story 1:
As a: maintainer

I want to:
remove the browser frontend, its edge Worker, its Node/Playwright toolchain and
the daemon's browser identity, grants, origin checks and browser-only listener

So I can:
change the daemon, the engine and the CI with less code to keep secure and
less test infrastructure to run.

### User Story 2:
As a: user who tried the prerelease web app

I want to:
upgrade without my daemon failing to start because of leftover web-app
configuration or state

So I can:
keep using the TUI, `awman remote`, `awman attach`, squad and worker push as
before, with a clear message that the web app was removed.

## Implementation Details:

Implement in this order. Each step must leave `make test` green.

1. **Web app and toolchain.** Delete `web/` (Next.js PWA, `web/edge`,
   `web/e2e`, `web/test`) and `tools/web-*.{mjs,sh}`. Remove the web `Makefile`
   targets, the CI `web` job (and its entry in the aggregate job's `needs:`),
   and every `web` suite, gate or cell in `ci/gates.toml` together with the
   `xtask` gate/manifest code that knows about it. Check `deny.toml`,
   `NOTICE.third-party.md` and license/SBOM tooling for npm-only entries.
2. **Browser authentication.** Delete `src/engine/auth/browser_{grants,links,reauth}.rs`,
   `src/data/browser_auth.rs`, `src/data/fs/browser_grant_store.rs`,
   `src/frontend/api/browser.rs` and `src/command/daemon_api/browser.rs`.
   Remove `Principal::Browser` and `RequestOrigin::Browser` and collapse every
   `match` that existed only to tell browsers apart. In
   `src/frontend/api/routes.rs`, remove the browser branch of `daemon_auth`
   (`browser_auth`), `BrowserRequest`, the CORS/allow-origin and browser
   security headers, the loopback Host check, the browser body limit and the
   browser fields of the loopback health response. Remove `GrantWatch`,
   `grant_ended` and `BROWSER_HELLO_LIMIT` from the frontend socket and
   terminal sockets, `AttachRefusal::GrantEnded`, the browser viewer case in
   `src/frontend/api/terminals.rs` and the browser exemption in
   `src/command/terminals/policy.rs`. Remove the `/v1/browser-links*`,
   `/v1/browsers*`, `/v1/browser-tickets` and `/v1/browser-reauth/*` routes and
   operations, the `browsers.*` `awman daemon api` actions and the
   `browser_links`, `browser_tickets`, `browser_reauth` and `web_frontend`
   capabilities.
3. **Launch contexts.** Delete `src/command/instance/launch_contexts.rs`,
   `src/data/launch_context.rs` and `src/data/fs/launch_context_store.rs`,
   and the launch-context handlers in `src/frontend/api/engine.rs`. **Do not
   delete `src/command/daemon_api/contexts.rs`,
   `src/frontend/api/contexts.rs` or `tests/component/daemon/contexts.rs`.**
   Despite the name, they are the WI 0146 keyed repo context API
   (`/v1/contexts/*`, a push command's `context_changes`) and are unrelated to
   launch contexts (D10). Remove `LaunchContextId`,
   `DaemonPaths::launch_contexts_file`, `configure_launch_contexts`,
   `Instance::{set_,}project_launch_roots`, the web-primary and launch-context
   rules in `src/command/instance/admission.rs`,
   `WEB_PRIMARY_RECONNECT_GRACE`, `FrontendKindWire::Web`,
   `BindingAuthorizer::LaunchContext`, `ActionCaller::Browser`,
   `ProjectCaller::Browser`, the `/v1/engine/launch_contexts*` routes and the
   `launch_contexts.*` actions and capability.
4. **Web-only projections and the browser listener.** Delete
   `src/command/daemon_api/web_projections.rs` with the
   `/v1/engine/catalogue` and `/v1/engine/prompts` routes and the
   `engine_catalogue` capability. Remove the built-in `loopback` listener
   (`LOOPBACK_LISTENER`, `HOSTED_WEBAPP_ORIGIN`), the `loopback_http`
   transport, `BrowserOrigin`, `allowedOrigins`, the browser revocation sink
   and the `browser_links`, `allowed_origins` and `browser_grants` fields of
   the listener status record. Keep named TLS listeners.
5. **Upgrade handling.** See the decisions below.
6. **Tests and docs.** See Test Considerations and Documentation.

### Decisions

- **D1. Callers.** The daemon recognises two principals, `Owner` and
  `ApiKey { id }`. Each remaining route keeps exactly its current owner/local
  and API-key rule (`Operation::allowed_for`, `local_only`, `pull`,
  `owner_local_automation`, and listener feature serving).
  `Operation::browser_only` is deleted with the routes it named, and
  `Operation::is_squad_env` with the browser rule that was its only user. No
  remaining route admits a caller it refused before. The before-and-after
  route table is extracted from `ROUTES` and the `Operation` predicates on
  both sides of the change and must not differ for any kept row.
- **D2. Origin and browser-shaped requests.** An `Origin` header never grants
  anything. To make sure no route becomes *more* permissive, a request on a
  **network** listener that carries an `Origin` header or any `Sec-Fetch-*`
  header is still refused with `403 origin_not_allowed`, after the existing
  hidden-route 404 and before authentication. That is what TLS listeners
  already do today (there is no allowlist on TLS). No CORS headers are ever
  sent. The local socket ignores `Origin` as before. The existing
  `Origin`/`Forwarded`/`X-Forwarded-For` 403 on owner-local automation
  operations stays. The URL-credential refusal (`query_carries_credentials`)
  applies to every request today, so it moves out of the deleted
  `src/frontend/api/browser.rs` into the router rather than being dropped.
- **D3. Leftover listener config.** A global config that still has a
  `daemon.network.listeners.loopback` block keeps loading. The block is
  ignored, and the daemon (and config load) warns once: "the web app has been
  removed; ignoring daemon.network.listeners.loopback". The same applies to
  any listener whose `transport` is `"loopback_http"` (the listener is
  ignored) and to `allowedOrigins` on any listener (the key is ignored). These
  keys are stripped before table-driven key validation, because unknown keys
  are otherwise a hard config error. They are never a reason to refuse to
  start. They are no longer accepted by `awman config set`, and they are
  dropped the next time awman writes the global config file. Without the
  special case, `loopback` would become a custom listener with no `listen`
  address and fail validation, which is why this has to be explicit. The name stays
  reserved: `config set` refuses it, and an environment or `--set` override for
  it is ignored with the same warning, so an old service unit still starts.
- **D4. Stale state files.** On startup the daemon deletes
  `$HOME/.awman/daemon/browser_grants.json` and
  `$HOME/.awman/daemon/launch_contexts.json` on a best-effort basis. A missing
  file is silent. Any other error is logged at `warn` and ignored, and never
  fails startup. Deletion is chosen over leaving them because the grant store
  holds browser credential material and the launch-context file holds host
  paths and environment-derived data. Neither has a reader any more, and
  silently keeping secrets nobody can revoke is worse than removing them.
- **D5. Frontend protocol: no version bump.** The subprotocol stays
  `awman.frontend.v1`. Only the removed web client ever sent `kind: "web"` or a
  non-null `launch_context`. The remaining wire is a strict subset, and a bump
  would break every older TUI thin client and `awman remote` client for no
  gain. One compatibility detail is required: `Hello` is
  `#[serde(deny_unknown_fields)]`, and current TUI and CLI clients serialize
  `"launch_context": null`. If the field were simply removed, older thin
  clients would be refused. So the hello must keep **tolerating
  `launch_context: null`** (an ignored legacy field) and refuse a non-null
  value with a clear `protocol_error` such as "launch contexts were removed
  with the web app". A `kind: "web"` hello is refused with a clear
  `protocol_error` such as "the web frontend kind is no longer supported"
  rather than an opaque decode failure. Both refusals happen before
  admission.
- **D6. `BindingAuthorizer` stays an enum.** It had four variants
  (`LocalOwner`, `LaunchContext`, `ApiPolicy`, `Pinned`). `LaunchContext` had
  two users. The web primary (roots = its launch contexts) goes away with the
  web app, and `ProjectCaller::Browser` in `daemon_api/projects.rs` goes with
  it. The other user is an **API-key engine frontend**, which `instance/host.rs`
  gave `LaunchContext { roots: [] }` so that it is not the local owner and no
  binding is authorized for it. Mapping that case to `LocalOwner` would widen
  an API key to local-owner project authority, so it gets a root-less variant
  instead: `BindingAuthorizer::ApiKeyFrontend` (principal `"api-key"`,
  `may_see` always false, every binding refused, action caller `ApiKey`).
  `Instance::{set_,}project_launch_roots` and `Dispatch::with_project_roots`
  become a boolean (`{set_,}project_api_key_caller`,
  `with_project_api_key`). The enum keeps four variants with distinct
  semantics. The principal string `"web-primary"` disappears.
- **D7. `awman link` stays.** It is *not* browser-only:
  `awman link https://server.example` links this machine to a work server
  (device flow or `--token`, WSP pull worker). Only the `web-XXXX-XXXX` browser
  target is removed (`LinkTarget::Browser`, `BrowserLinkRequest`,
  `prompts::browser_link_approval`, `confirm_browser_link`, the catalogue's
  browser wording and the "browser code" argument help). A `web-…` argument
  now fails as an invalid target with the message "browser linking was removed
  with the web app; expected https://server.example". `ShortCode` had no
  other user and is removed; `engine/auth/device_flow.rs` keeps the
  work-server poll schedule.
- **D8. Web projections.** Only `web/` reads `web_projections.rs`
  (`GET /v1/engine/catalogue`, `GET /v1/engine/prompts`). No Rust client, test
  client or doc outside the web sections uses them, so they are deleted, not
  moved. The catalogue unit test in
  `src/command/dispatch/projections/optional_enum_tests.rs` keeps only its
  markdown-reference assertion.
- **D9. Workflow view stays unchanged.** `client_view` in
  `src/command/daemon_api/workflow_view.rs` (re-exported by
  `src/frontend/api/workflow_view.rs`) serves the public worker and squad
  workflow routes and the worker event stream (`src/command/worker/events.rs`),
  documented since WI 0137 for API clients. The TUI's
  `frontend/tui/workflow_view` is a separate renderer. No field or route is
  web-only, so nothing in either module is removed.
- **D10. Repo context API is not launch contexts.** `/v1/contexts/*`
  (`CoreContext*` operations and `WorkerCommandsContextChanges`, served by
  `src/frontend/api/contexts.rs` over `src/command/daemon_api/contexts.rs`,
  tested by `tests/component/daemon/contexts.rs`) is the WI 0146 durable repo
  context and stays, with its suite registration. The original plan listed
  `src/command/daemon_api/contexts.rs` and `tests/component/daemon/contexts.rs`
  for deletion. That was a naming mix-up, corrected here. `/v1/grants*`
  (`CoreGrants*`) are prerequisite grants and stay.
- **D11. Hosted preview.** The `awman.prettysmart.dev` preview and its
  Cloudflare deployment live outside this repository. Take them down, or
  replace them with a removal notice, when this ships. This is recorded as a
  release task, not code.

## Edge Case Considerations:

- A global config with `daemon.network.listeners.loopback.{enabled,listen,features,allowedOrigins,transport}`
  in any combination, including `enabled: true`, loads with a single warning
  and starts the daemon without that listener.
- A custom listener set to `transport: "loopback_http"` is ignored with a
  warning. Other listeners still bind. A custom listener with
  `allowedOrigins` on TLS loads with the key ignored.
- A browser tab still open on an old build, or any client, sends requests
  with `Origin` to a TLS listener: refused `403 origin_not_allowed` as before.
  Requests to the old loopback port fail to connect, because nothing listens
  there.
- An old TUI thin client (v0.15.x) sends `launch_context: null`: admitted
  unchanged.
- A crafted hello with `kind: "web"` or a non-null `launch_context`: clear
  `protocol_error`, nothing admitted.
- `awman link web-ABCD-EFGH`: invalid-target error. `awman link https://…`
  works unchanged.
- `browser_grants.json` or `launch_contexts.json` that is unreadable, a
  directory, or locked (Windows): startup logs a warning and continues.
- `RequestOrigin` is not persisted (worker jobs persist `JobOrigin`, a
  different type), so removing the `Browser` variant needs no stored-data
  migration. Double-check this when removing it.
- `/v1/status` drops `browser_links`, `allowed_origins` and `browser_grants`
  from listener records. Make sure no in-repo client deserializes them as
  required fields.

## Test Considerations:

- Delete `tests/component/daemon/{browser,browser_reauth}.rs` and their
  registrations (keep `contexts.rs`, see D10). Move the `web/` fixture that
  `tests/component/daemon/automation_routes.rs` compiles in with
  `include_str!` into the Rust test tree before `web/` is deleted. Switch the
  daemon component harness listener (`tests/component/daemon/support.rs`) from
  `loopback_http` to `tls`; the router is transport-agnostic. Delete the browser-grant unit tests in
  `src/frontend/api/frontend_socket.rs`, `src/engine/auth/*`, `admission.rs`
  and `host.rs`.
- Add or adjust tests at the lowest useful tier:
  - Former browser-grant routes (engine, projects, `/v1/status`,
    `/v1/terminals*`, squad except env) refuse everything except owner/local
    or an API key, exactly as before: no key gives 401, a key on a listener not
    serving the feature gives 404.
  - An `Origin` or `Sec-Fetch-*` header never authorizes. On a network listener
    it is refused with 403 (D2). On the local socket it changes nothing.
  - A frontend hello with `kind: "web"` or a non-null `launch_context` is
    refused with a clear error. `launch_context: null` is still accepted (D5).
  - A global config with a `loopback` listener block, a `loopback_http`
    listener or `allowedOrigins` loads and warns. The daemon starts (D3).
  - Stale state files are removed on start, and an unremovable one does not
    fail start (D4).
  - `awman link web-…` is refused and the work-server target parses (D7).
  - Existing suites for `/v1/terminals`, `awman attach`, the engine frontend
    socket and TUI thin client, worker push over named listeners and squad pass
    unchanged.
- `rg -i 'browser|web.?app|launch_context|loopback_http|web-primary' src crates tests xtask`
  returns only deliberate matches (OAuth/device-flow "open in browser", git
  remote `origin`, release tooling's GitHub web URLs, and the D3/D5/D7 removal
  messages and their tests).
- Every suite stays registered in `ci/gates.toml`, and no gate references the
  removed web suite.

## Codebase Integration:

- Follow established conventions, best practices, testing, and architecture
  patterns from the project's aspec.
- Layering: the config-key stripping in D3 belongs to Layer 0 config loading,
  the state cleanup in D4 to daemon bootstrap, and the hello refusals in D5 to
  the Layer 2 admission / Layer 3 socket boundary. Nothing new is added to
  shared code.
- Shared code (frontend socket, `/v1/terminals`, workflow view, the engine
  frontend protocol used by `engine/remote/frontend_client.rs`) loses only its
  browser hooks.
- Security review with `.agents/skills/security-review`, including the
  before-and-after route-authorization diff.

## Documentation

- Delete `docs/20-webapp.md` and remove it from `docs/contents.md`.
- Update `docs/09-api-and-remote-mode.md` (launch-context, catalogue/prompts
  and browser routes; the "browser grant" auth column),
  `docs/16-daemon.md` (the loopback listener, `loopback_http`,
  `allowedOrigins`), `docs/19-engine-and-frontends.md` (web frontend kind,
  launch contexts) and `docs/14-command-reference.md` (`awman link` loses the
  browser target but stays).
- Update `aspec/foundation.md`, `aspec/architecture/{design,security}.md`
  (browser principal and origin model), `aspec/uxui/cli.md`,
  `aspec/devops/{testing,cicd,localdev}.md`, and remove "web" from the
  interface list in `AGENTS.md`.
- Mark WI 0159 and WI 0160 as superseded by this item (not deleted), and
  update their rows in `aspec/work-items/README.md`.
- Add an unreleased release-notes entry: the prerelease web app has been
  removed; `awman link` no longer approves browser (`web-…`) codes but still
  links work servers; an existing `daemon.network.listeners.loopback` block,
  any `loopback_http` listener and `allowedOrigins` are ignored with a warning
  and dropped when awman next writes the config; stale browser grant and
  launch-context files are removed on daemon start.
