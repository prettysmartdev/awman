# Offline workspace dependency fixture

These are owned test packages, version 1.0.0. The lock pins both tarballs by
SHA-512; `MANIFEST.sha256` pins the complete application bytes. The component
suite verifies both pins, package OS constraints, executable bits and all 4096
files. `build.sh` regenerates deterministic tar/gzip bytes with GNU tar,
OpenSSL and a POSIX shell; it uses no registry.

The two optional packages accept only Darwin or Linux. Loading the wrong
package throws, and `npm test` checks that only the native package exists and
its executable symlink works. `npm run discovery` opens 4096 files through
four workers, each holding at most 32 descriptors. They are platform-specific
JavaScript packages, not compiled native addons; this fixture does not qualify
an arbitrary native addon's ABI.

Runtime probes require an already-loaded immutable image, named by
`workspace-node-image=sha256:<64 hex digits>` in
`AWMAN_TEST_HOST_RESOURCES`. It must contain Node **22.14.0**, npm **10.9.2**,
POSIX sh, timeout, awk, su and a node user with UID 1000. No probe pulls an image or uses a registry. The guest
checks these versions; a missing fixture is BLOCKED. On a Mac, name the installed system executables with
`workspace-host-node=/opt/homebrew/bin/node` and
`workspace-host-npm=/opt/homebrew/bin/npm` for the host leg. Their canonical
files must be in /usr/bin, /usr/local or /opt/homebrew; HOME and npm config
remain private.
All caches, checkouts, configuration and HOME directories remain private.

Run the registered `boundary-workspace-exclusions-docker` or
`boundary-workspace-exclusions-apple` suite with the corresponding named engine
grant. `guest-workspace-exclusions` uses the builtin guest driver and the
verified guest archive; that archive must also supply the tools above. The
currently published shell-only guest archive is insufficient for the Node leg.
Every positive journey first requires the runtime's production support cell;
refusal reports BLOCKED and cannot qualify a runtime.

The `boundary-workspace-exclusions-apple-comparison` suite needs an isolated
Apple test host, the immutable image, working native lsof/fs_usage telemetry
and `apple-exclusion-fd-ceiling=<approved safe ceiling of at least 32768 below the host VM limit>`.
Tracing permissions must already be granted; the harness never escalates.
It runs three disposable baseline/shadow pairs, using 2 CPUs, 1024 MiB and the
same bounded workload, with per-run deadlines and a 600-second suite budget.
It discovers only the VM matching its owned execution, samples all its numeric
host descriptors before/during/through two seconds of idle before teardown,
and traces total opens and opens on its entire sole host share. Thus there
are no unmeasured secondary shares in this comparison. Unknown VM attribution,
missing/lost/truncated telemetry, unobserved baseline share activity or
insufficient headroom blocks the measurement. Failed installs, crashes and
timeouts remain distinct run outcomes. A completed comparison does not claim
that a hang was reproduced or fixed.

The comparison is written after each run to the evidence root under
`workspace-exclusions/apple-<owned-id>.json` and also to the sandbox evidence note
`apple_workspace_comparison`, including the runtime version, immutable image,
resource settings, all samples and each outcome. Keep the runner's evidence
root when collecting native results. No measurements have been made in the
Linux development container.
