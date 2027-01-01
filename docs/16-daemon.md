# The daemon

The awman daemon is one long-running process for the features you enable. It
provides an owner-only local listener for the CLI and TUI, shares execution
capacity between features, and can serve selected features through named
network listeners configured under `daemon.network.listeners`.

## Features

The daemon has three features:

- **worker** runs pushed commands and pulled work-server leases. Linked servers
  register with WSP; automatic claims and manual picks share worker capacity.
  Pull management routes are available only on the local listener.
- **squad** evaluates scheduled tasks and runs squad work.
- **engine** hosts TUI sessions (instances) inside the daemon, so a TUI can run as a thin terminal on top of it. The TUI behaves exactly like the normal builtin TUI; see [The Engine and Frontends](19-engine-and-frontends.md).

Features are configured globally. Enable or disable one while the daemon is
running with `awman config set`; these settings apply live:

```sh
awman config set daemon.features.worker.enabled true
awman config set daemon.features.squad.enabled true
awman config set daemon.features.engine.enabled false
```

At least one feature must be enabled when starting the daemon. Disabling the
last persistent feature while it is running leaves the daemon available with
no features until you stop it or enable one again.

### Squad as a shared presence

When the squad feature is on, the daemon holds one shared Squad presence: a permanent dashboard plus a tab for every task run in progress. It exists once per daemon, whichever TUIs are connected, and it is available on the local owner-only socket even while the engine feature is off or draining. It isn't offered through network listeners or API keys. Every TUI that selects Squad sees the same task tabs and the same state; a TUI started later restores them. Quitting a TUI never stops a run; closing a running task's tab does, for everyone. Stopping and restarting the squad feature gives the presence a fresh start, and tabs of runs the daemon no longer holds disappear from every TUI. See [squad](12-squad.md#squad-in-the-tui).

Squad's task tabs cannot be driven by typed commands, new user-opened tabs or quit requests from the TUI that shows them; they are workflow views of runs the squad scheduler owns.

The engine feature can also start **ephemerally** when a TUI needs it, when
`daemon.features.engine.allowEphemeral` is enabled. An ephemeral engine is
shown as such in status and shuts down after its idle timeout. When the last
ephemeral feature idles out, the daemon exits. Ephemeral features are local
only and are never exposed through the network listener.

Engine behavior is controlled by four live, global settings:

| Key | Default | Meaning |
|---|---|---|
| `daemon.features.engine.enabled` | `false` | Keep the engine on persistently. |
| `daemon.features.engine.allowEphemeral` | `true` | Let a TUI start the engine on demand. |
| `daemon.features.engine.idleTimeout` | `15m` | How long an unused ephemeral engine stays up. |
| `daemon.features.engine.maxConcurrentJobs` | `8` | Engine jobs run at once. |

A persistent engine stays up until you disable it; an ephemeral one is started on demand and stops once it has been idle for `idleTimeout`. To make it persistent:

```sh
awman config set daemon.features.engine.enabled true
```

List the TUI instances the engine is hosting:

```sh
awman daemon api instances.list
```

See [The Engine and Frontends](19-engine-and-frontends.md) for choosing between the builtin and daemon backends.

## Worker push and pull

The worker feature has two directions. **Push** accepts sessions, commands, and
one-shot runs from clients such as scripts or `awman remote`, using the
`/v1/worker/*` API. **Pull** lets a worker connect to a work server and claim
its queued jobs. The daemon registers linked servers, claims when capacity is
available, and runs accepted leases through the same command dispatcher as push.
Queue and claim return `503 pull_disabled` while pull is disabled or draining.
Network API access exposes worker push only; pull routes are local-only.

Link a server and manage its configuration with the commands described in
[Workers and Work Servers](17-workers-and-work-servers.md#link-a-work-server).
That guide also documents the `workServers.*` settings, labels, claim modes,
and WSP v1 for server authors.

### Workspace snapshots

The owner of this computer can save the files of a remote push session as a
[workspace snapshot](09-api-and-remote-mode.md#workspace-snapshots), also while
a command runs, and start another session from it on any machine.
`daemon.features.worker.snapshotMethod` says how new snapshots are stored. The
only value, `git-refs`, keeps them under hidden refs in the session's own
repository.

A session that has taken a snapshot keeps a private copy of its Git data in a
directory named `awman-push-…` beside its clone, which makes the next snapshot
cheaper. It is deleted when the session closes or the daemon stops, and what a
killed daemon leaves is deleted when the worker starts again. If a container of
the session may still use it then, because a command is still marked as running
or being cleaned up, it goes with a later start or when the session closes.
[`awman clean`](13-cleaning-up.md) removes the whole directory of an ended
session, but never a snapshot in a repository:
[release](09-api-and-remote-mode.md#release-snapshots) those you no longer need.

### Worker status

Run `awman daemon status` to see push jobs and linked work servers. For machine-readable status, use `GET /v1/status`; see [API conventions](09-api-and-remote-mode.md#api-conventions).

### Lease management

The local daemon API can list recorded leases and release an active lease. These
are local management actions, even when the daemon's network listener exposes
worker push:

```sh
awman daemon api leases.list
awman daemon api leases.list server=team state=active
awman daemon api leases.release id=lease_0123456789abcdef0123456789abcdef reason=user_declined
```

`leases.list` accepts `server`, `state`, `limit`, and `cursor`; use
`state=active` for held leases. `leases.release` takes a `lease_…` ID and
optional `reason` (`user_declined`, `ineligible`, `shutdown`, or `error`) and
`message`. The default reason is `user_declined`. A release with reason
`shutdown` also pauses claiming for a minute, which is what
`awman daemon stop --now` relies on; a daemon that keeps running resumes
pulling afterwards. The actions map to
`GET /v1/worker/leases` and `POST /v1/worker/leases/{id}/release`.

## Start, stop, status, and logs

Start in the foreground. Ctrl-C stops it gracefully, letting running work drain; a second Ctrl-C cancels running work, releases pull leases and still removes the daemon's endpoint before it exits; a third exits at once:

```sh
awman daemon start
```

To start in the background, use the operating system service manager when
available:

```sh
awman daemon start --background
```

Stop gracefully; running work drains before exit. The daemon waits for active
pulled leases to finish. Use `--now` to release pull leases with reason
`shutdown` before cancelling remaining worker and squad commands:

```sh
awman daemon stop
awman daemon stop --now
```

`awman daemon stop` asks the daemon to shut down through its local listener; it
never signals the process ID in `awman.pid`. If a daemon holds the data folder
but does not answer there, `stop` says so instead. If it is still starting,
retry in a moment; otherwise stop it through whatever started it, such as the
service manager or the container. Ctrl-C and `SIGTERM` still stop it gracefully.

Inspect feature states, listeners, capacity, queued work, and any degraded
features:

```sh
awman daemon status
awman daemon status --json
```

Status groups the process summary, features, and listeners into separate
sections. The feature table aligns state, running, and queued columns;
indented lines show instance counts, worker push/pull summaries, and diagnostics.
Each feature is `on`, `off`, `ephemeral`, `draining`, or `degraded`.
It includes the oldest queued age when
available, restart/error details for a degraded feature, engine idle-out time,
shared capacity, and local/network listener state. Each network listener is
listed by name, address, transport, selected features and any bind error.
The status command reports
`awman daemon is not running` when no daemon is available.

Read the daemon log or follow it until Ctrl-C:

```sh
awman daemon logs
awman daemon logs --follow
```

The log records lifecycle events, not agent output:

- features starting, stopping, crashing, and restarting
- engine instances, frontends attaching or detaching, and tabs opening or closing
- commands starting and finishing (with exit code or error)
- agent containers launching and exiting
- workflow runs starting and step transitions
- API sessions, queued commands, and squad runs

Container output stays in each command's own logs. To see more detail, start
the daemon with `RUST_LOG=debug`, which adds lines such as container names and
pending dialogs.

### One daemon per data folder

Only one daemon can use a data folder (`AWMAN_HOME`, otherwise
`$XDG_DATA_HOME/awman`, otherwise `~/.awman`). A running daemon holds an
operating system file lock on `data/daemon/awman.lock` in that folder, from
startup until it has finished shutting down. The operating system releases the
lock when the process ends, however it ends.

The lock decides whether a daemon is running. These files sit beside each other
in `data/daemon/`:

| File | Purpose |
|---|---|
| `awman.lock` | Locked by the running daemon. |
| `awman.start.lock` | Locked briefly while a daemon starts and while commands check for one. |
| `awman.pid` | The daemon's process ID, for information. It does not show that a daemon is running. |

The two lock files stay after the daemon stops. That is normal: a file being
there does not mean it is locked. **Do not delete or replace them.** Removing
`awman.lock` under a running daemon lets a second one start on the same data.

A second `awman daemon start` on a folder in use fails with:

```text
the awman daemon is already running (PID 1234); stop it with `awman daemon stop`
```

To find that daemon, run `awman daemon status` with the same `AWMAN_HOME` (and
`XDG_DATA_HOME`) as the daemon. It shows the PID, uptime and version. A daemon
that is still starting or does not answer is reported as not running, although
it keeps the folder and a new start is still refused. Its PID is then in the
message above, or in `data/daemon/awman.pid`. If the folder is shared between
machines or containers, the PID belongs to the one that runs the daemon, so look
there.

A start can also fail with
`the awman daemon is already running or starting (PID unavailable); retry in a moment`,
when no usable PID has been written, or with
`another awman daemon is starting (lock held at <path>); retry in a moment`.

### Restarting after a crash or a killed container

A daemon that was killed, or whose container or machine stopped, starts again on
the same data folder with no manual cleanup. This includes a container or
Kubernetes pod that restarts on a persistent volume, even when the new daemon
gets the same process ID as the old one. A leftover `awman.pid` or lock file does
not block the start, so an entrypoint or init container has nothing to delete. If
a start is still refused as already running, a daemon is holding the folder: find
it rather than removing files.

The lock files must belong to the user that runs the daemon and give no access
to group or others, so keep the same user ID across container restarts. Some
platforms add group permissions to the files on a volume when they mount it
(Kubernetes does this for a pod with `fsGroup`), and awman then refuses to start
with `is accessible to other users`. Don't set `fsGroup` for this volume; run the
container as the user that owns it, and make files that were already changed
owner-only again (`chmod 600`).

When upgrading from awman 0.16.0 or earlier, stop the old daemon first, along
with anything that would restart it, and do the same before going back to an old
version. Older daemons take no lock. A new one does not replace an old daemon
that answers on its local listener, but starting both at the same time is not
protected.

### Network file systems

Keep the data folder on a local disk when you can. One daemon per folder depends
on file locks that work between every machine that can reach the folder. On NFS,
SMB/CIFS and some Kubernetes (CSI) volumes this depends on the server and mount
options: some keep locks local to one machine, which awman cannot detect, so two
daemons could both start. Before relying on such a volume, check on your own
mounts that a second machine is refused while a daemon runs, and that it can
start after the first one is killed (releasing a remote lock can take a while).
Otherwise use storage that only one machine can write to at a time.

If the volume does not support locks, or a lock file cannot be opened safely,
the daemon does not start:

```text
cannot lock /data/awman/data/daemon/awman.lock (<cause>). Check lock support and permissions, or move AWMAN_HOME to a local filesystem with working file locks
```

The message can name `awman.start.lock` instead. Read the cause in parentheses:
fix the ownership or permissions if it names them, or enable locking on the
mount. Otherwise set `AWMAN_HOME` to a folder on a local file system, moving your
existing data there while no awman process is running. Deleting the lock file
does not help.

### Work that a stop interrupted

A daemon that starts ends or queues again the commands that were running when
the last one stopped, and stops the containers they left;
[After a daemon restart](09-api-and-remote-mode.md#after-a-daemon-restart) has
the rules. Sessions, queued commands and results survive a restart.
[Session leases](09-api-and-remote-mode.md#session-leases) continue with the time
they had left, and one that ran out meanwhile ends at the start.

A container that does not stop, or a runtime that hangs or is not there, does
not keep the daemon from starting. The daemon waits at most two seconds for
these containers and then goes on trying in the background, with a kill. Until
the runtime confirms that they are gone, only the sessions they belong to are
held back; `cleanups_pending` in `GET /v1/status` says how many commands that
concerns. While the runtime itself hangs, awman can't say when a container will
be gone.

## When the disk is full

A full disk does not stop the daemon, but work that needs to save something can
fail. Log lines that cannot be written are dropped, so `awman daemon logs` may
have gaps and may not show that the disk filled up. Look for a message
containing "no space left on device" (in upper or lower case) in the result of
the affected command or run instead:

- **Workflows.** A run that cannot save its state fails and stops its running
  step containers. Nothing is left paused. The same applies to a workflow you
  run yourself with `awman exec workflow`.
- **Squad.** `awman squad --headless` reports `runs cannot be recorded: …` while the
  scheduler cannot write. A run whose outcome could not be saved still shows that
  outcome, and the daemon retries the save on each scheduler tick. The task is
  not evaluated again until the save succeeds.
- **API commands.** If a command's log or completion cannot be written, its log
  stream ends with an `operation_error` event (`code` `storage_error`, `reason`
  `storage_full`), and the command can stay `running` until the daemon restarts.

To recover:

1. Free space on the filesystem that is full, usually the one holding `~/.awman`
   or your repository. [`awman clean`](13-cleaning-up.md) can reclaim some.
2. If squad is enabled, wait until `awman squad --headless` no longer reports that
   runs cannot be recorded. Stopping the daemon before then loses the unsaved
   outcomes, and those runs are recorded as `interrupted` instead.
3. If an API command reported `storage_full`, restart the daemon so it can
   [recover the command](09-api-and-remote-mode.md#after-a-daemon-restart). Do
   not submit the task again.
4. Resume or run again whatever else failed. For a workflow, see
   [Resuming after a full disk](05-workflows.md#resuming-after-a-full-disk). A
   squad task is evaluated again on its schedule, later than usual after a failed
   run; [`awman squad trigger <name>`](14-command-reference.md#awman-squad-trigger)
   asks for an evaluation on the next tick.

## Local listener and API management

The daemon creates an owner-only Unix socket on Unix systems or a named pipe on
Windows. The CLI and TUI use this local listener; it does not require a network
API key. `awman daemon api --list` lists the supported local actions and their
routes. For example:

```sh
awman daemon api features.list
awman daemon api features.get feature=worker
awman daemon api keys.list
awman daemon api keys.create name=ci
```

A newly created key is printed once. The key list shows names, IDs, creation
and last-use times, never key material. Revoke a key by its ID:

```sh
awman daemon api keys.delete id=key_…
```

Rotate a key by creating a replacement, updating clients to use it, then
deleting the old key. There is no separate refresh operation.

The API client can also send a raw local request with `--raw METHOD /v1/path`
and an optional `--data JSON`, `--data @file`, or `--data -` (stdin). These
management actions use the local listener and are not sent through `awman
remote`.

## Network listener

Each named network listener has its own address, transport, feature list,
and TLS certificate names. The built-in `default` listener is disabled and
serves `worker` over TLS at `127.0.0.1:9876` when enabled. Custom listeners
start disabled with no features and need an explicit `listen` address. A
listener exposes only the features listed for it. The feature choices are
`worker`, `squad` and `engine`; `engine` is permitted only on a listener bound
to a loopback address.

The `enabled`, `listen`, `transport`, `features` and `tlsSans` fields belong
under `daemon.network.listeners.<name>`. A leftover global config block for
`daemon.network.listeners.loopback`, any listener whose `transport` is
`loopback_http`, or an `allowedOrigins` field is ignored with one warning when
loaded; awman drops these obsolete entries the next time it writes the global
config. The listener
name `loopback` stays reserved, so `awman config set` refuses it, and `--set` or
environment values for it are ignored with the same warning. `listen` is a
`host:port` address (bracket IPv6 literals); changing it requires a daemon
restart. The other settings reload live. `tls` is the only `transport`: network
listeners always use TLS. Certificates include the
listener IP unless it is unspecified, plus configured `tlsSans` DNS names or
IP addresses. Network requests use named API keys created through
`awman daemon api keys.create`; without a key, those requests are refused.

For example, enable the default worker listener with:

```sh
awman config set daemon.network.listeners.default.enabled true
awman config set daemon.network.listeners.default.listen 0.0.0.0:9876
awman config set daemon.network.listeners.default.features worker
awman config set daemon.network.listeners.default.tlsSans api.example.org
```

If the network address cannot be bound, `awman daemon status` reports the address and error. The local listener and enabled features keep running.

### Containers and the Docker socket

When awman runs in a container and the listener binds to a non-loopback
address, the **Docker socket mount is the real trust boundary**. Anyone who can
use that socket can control the host Docker daemon and may gain host-level
control. TLS and API keys protect requests to awman; they do not make an
untrusted Docker socket mount safe. Restrict access to the container and its
socket mount accordingly.

## Automation terminals and settings profiles

The daemon can own an agent's terminal on behalf of a local program. A client
sends `chat` with `--automation` and `--settings-profile NAME` (or `exec prompt`
with `--automation` and `interaction: "interactive"`) over the **owner-only local
socket or named pipe**, then drives the agent with guarded turns over the
terminal WebSocket. See [Automation, turns and terminals](09-api-and-remote-mode.md#automation-turns-and-terminals)
for the protocol.

- **Local owner only.** Profile selection, `agents profile list|close|delete` and the
  automation `chat` are refused on the network listener, through a forwarded
  hop and to work servers (HTTP 403 `forbidden`). The owner check is repeated
  when a queued command actually starts. Remote TCP use of these features is not
  qualified.
- **The daemon owns the terminal.** The agent keeps running with no client attached.
  A viewer can disconnect and reconnect, which restores the screen and the current
  status but never replays turns, resubmits a task or takes control. The terminal
  ends when the agent exits, the command is cancelled or the owner closes the
  execution.
- **Restarts.** If the daemon stops while an execution is running, the execution is
  recorded as lost (`execution_lost`, or `delivery_unknown` when a task was reserved but
  never seen consumed) and is **not** re-queued or replayed. Its result names the native
  conversation if the agent had reported it. The daemon stops what the run left, saves
  its history and releases the profile by itself; until cleanup is confirmed the profile
  stays `closing`, and the daemon keeps trying. Continue with `--agent-session` and an explicit prompt in a new
  execution (not with OpenCode 2.x, whose conversations awman does not save). A run that
  was sent with command secrets needs them again within 24 hours,
  and a credential that changed since refuses that conversation
  (`credentials_changed`); see
  [Resuming after a crash](03-agent-sessions.md#resuming-after-a-crash).
- **Completion and storage failures.** A turn counts as complete only after its result is
  recorded and its lifecycle events are durably written. If recording fails, the command ends
  with a storage error, further task input stops and nothing is retried or resent. If the
  result is recorded but its events could not be published, the command reports
  "completion recorded, not yet published": restart the daemon and it publishes them once from
  the recorded result. Do not resubmit the task to repair publication. A result larger than
  8 MiB is reported as `result_too_large` with no final message and is not a verified success.
- **Timeouts.** `agents.automation.startupTimeout`, `cancelTimeout` and
  `outputDrainTimeout` ([Configuration](07-configuration.md#automation-timeouts)) are read
  when each launch starts; changing them never affects a running execution. They are
  separate from `agents.stuckTimeout`, which only reports a quiet agent.
- **What the daemon advertises.** `/v1/status` lists `settings_profiles`,
  `native_session_resume`, `agent_capabilities`, `agent_automation`, `terminal_turns`,
  `automation_results` and `agent_turn_records`, and the four agent lifecycle event kinds.
  It does not advertise credential live update or restart, which are not offered.
- **Image preparation.** `awman ready --prepare-only` is an ordinary `ready` option and
  works for the daemon's runtime and agents like any other launch;
  see [Runtimes](11-runtimes.md#native-modes-profiles-and-automation-by-runtime).
- **Windows.** The refresh coordination that prevents two awman processes from refreshing
  one credential at once is not available on Windows, where each process serializes its own
  refreshes and logs that limitation.

## Runtime and process settings

The daemon resolves its runtime (`runtime.kind`), the builtin state directory and the
credential-refresh settings once, at startup, from the global config, `AWMAN_*` variables and
any `--set` on `awman daemon start`; the startup `--set` values are what the daemon actually
uses, so check them rather than only the file. Commands submitted to a running daemon cannot
change them: a command whose `--set` (in API `args`) or repository config asks for a different
value is refused with HTTP 409 `process_scoped_setting`. Restart the daemon with the value you
want, or change the global config and restart. A value equal to the running one is accepted.
See [Settings fixed for an awman process](07-configuration.md#settings-fixed-for-an-awman-process).
A runtime that cannot start is an explicit startup failure, never a silent switch to Docker.

## Storage

The daemon and foreground automation runs share one database, `~/.awman/data/awman.db`. On
first use after an upgrade from a layout that kept it in `~/.awman/api/`, awman moves it,
verifies the copy and leaves the original as `awman.db.pre-migration` (see
[Cleaning up](13-cleaning-up.md)). An interrupted move resumes on the next start. If a
database exists in both places, awman changes nothing and refuses to start with a message
naming both files: stop every awman process, back up both databases (with their `-wal` and
`-shm` files), move the one you do not want to another directory (do not delete it), and
start again. awman never merges them. Another awman process that is migrating makes a new
one wait up to 30 seconds, then fail with a retry message. If the daemon cannot open its
database, commands fail with a storage error rather than running as a separate foreground run.
Do not edit `awman.db.migration.json` or `.awman.db.migrating-*` in the data directory; they
are the migration's in-progress state.

## Configuration reference

The daemon-specific settings live under `daemon.*` in global configuration.
See [Configuration](07-configuration.md#reference-all-keys) for defaults,
environment variable names, and all feature-specific worker and squad settings.

`daemon.terminal.cols` and `daemon.terminal.rows` set the starting dimensions
for daemon-managed interactive terminals (120×40 by default). A changed size
applies to new terminals; an already running terminal retains its size.
`daemon.terminal.remoteInput` defaults to `false`; network viewers can send
input only when this setting and the command's remote-input permission are
both enabled.

Squad runs are always interactive, with no setting for it; a leftover
`daemon.features.squad.interaction` or `daemon.features.squad.allowOverride` value
is ignored with a warning. The `daemon.features.worker.push.interaction` setting
selects `interactive` PTY mode or `headless` piped mode for pushed worker jobs
(headless by default), and the worker's `allowOverride` (true by default)
controls whether a particular run can request a different mode. The settings
are live and global; denied overrides fail before the run is queued.
`daemon.features.worker.pull.interaction` controls pulled jobs (`interactive` by default), with per-server defaults in `workServers.<name>.interaction`. Refused overrides are released as ineligible before cloning. Linked manual servers register for queue listing; automatic servers claim when shared execution capacity is available. See [Workers and Work Servers](17-workers-and-work-servers.md) for supported execution fields.


## Live changes and shutdown

Disabling a feature applies immediately: new work is refused while accepted jobs drain. Config reload returns without waiting for those jobs. Re-enabling during a drain starts the feature again after its accepted work finishes. Invalid config or a failed feature startup preparation leaves the previous config and active features in place.

`awman daemon stop` stops accepting work and waits, without a time limit, for accepted jobs and pulled leases to finish. Use `--now` to release pulled leases with reason `shutdown` and cancel running work, or send a second shutdown signal to escalate an ongoing drain.

Squad environment persistence is initialized when squad is first enabled. Changing `daemon.features.squad.envPersistence` preserves values in memory. Opting out waits for an active persistence write, prevents queued and future writes to the old backend, and clears its stored item on a best-effort basis.

A feature recovering from a crash reports `degraded`: reads remain available and new work returns `503 feature_degraded` until recovery completes. Network status lists the features actually exposed, excluding ephemeral features.

Worker create routes accept a valid W3C version 00 `traceparent` header. The command record and queue status metadata retain it with the source listener (`local` or `network`); malformed trace headers are ignored.
