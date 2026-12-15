# Current patch and carried provenance

The final compatibility-migration section records the current complete patch
hash and reproduction instructions. The original carried-patch provenance
below is historical: its scope and patch hashes describe the baseline before
this dependency migration. Its runtime and security fixes remain included.

## Original carried patch

# Private kernel memory, lifecycle locks and host-shared cache bound

Published crate: `microsandbox-runtime 0.7.8`, SHA-256
`b9748ae73d3b183f52f13bf1c41fe216268978ff24fbd8a3a628f14cf8cc874e`.
Upstream revision: `7b7b9dc89e9a1c77801918f7833c3381d1754579`.
License: Apache-2.0; LICENSE is the upstream text (SHA-256
`a276ca3381fefb9cde42fccae847856085c76027557d62eee83f057eb6c53433`).

`upstream.diff` (SHA-256
`80741f490617bacb3b4c7998097f9476a8822ef04142b387ea909061dfcff699`)
is the verbatim `diff -u` of each changed source file against the published
crate, in path order, labelled `a/<path>` and `b/<path>`. It carries three
changes, in `lib/client/ipc.rs` and `lib/runner/vm.rs`.

## Private kernel memory

The patch enables `Vm::set_private_memory_boot(true)` for fresh Linux x86_64
boots. The
published `msb_krun =0.1.41` private boot path copies the callback kernel into
independently owned guest RAM. This preserves the static callback's idempotence
without mapping its shared allocation writable into guests. Checkpoint restore
retains its existing memory ownership path; awman's worker refuses restore
invocations.

## Lifecycle lock mode

The Unix lifecycle lock is created with mode `0600`, instead of inheriting a
potentially group-writable `0666 & ~umask` mode. The private worker requires a
regular owner-writable lock with no group/other writers; common developer umask
`0002` otherwise prevents every guest from starting. Existing file permissions
and the worker's validation are unchanged. The upstream exclusivity/reuse test
also checks that newly created locks grant no group/other access.

## Bounded guest cache for host-shared directory mounts (WI 0155)

`lib/runner/vm.rs` gives a host bind mount (a directory mount that is not a
sandbox-owned volume) a directory-entry and attribute cache lifetime of one
second (`HOST_SHARED_CACHE_TIMEOUT`, applied by `host_shared_cache_timeout`)
instead of the passthrough backend's five-second default. Sandbox-owned
volumes, the runtime control mount and root file systems keep the default; a
shorter backend default is never lengthened. Caching is not disabled.

Why. A bound host directory has writers the guest kernel never hears about
(host Git, editors, another sandbox on the same folder). The published runtime
passes no timeout, so the guest could act on a remembered name or size for five
seconds after the host changed it.

The filesystem patch reports a replaced single-alias object as stale on the
next request reaching the backend, independent of this timeout. The timeout
also bounds cached names/attributes for in-place edits, undetected inode reuse
and surviving hard-link aliases. It does not guarantee immediate freshness
in those cases. See the filesystem PATCH.md qualification limits.

One second retains caching while shortening the previous five-second window.
It can increase metadata round trips for repeated traversals that used to hit
the cache between one and five seconds; the throughput impact requires native
measurement. No retained benchmark in this change establishes a microsecond
cost or a large-checkout performance bound. Sandbox-owned volumes retain their
default, and single-file mounts retain their existing zero timeouts.

Reproduce by verifying and extracting the published crate, then applying
`patch -p1 < upstream.diff`. No other upstream source is changed.

Validation: registered guest boot, concurrent guest lifecycle and artifact boot
suites on Linux KVM. Native evidence is recorded with WI 0124; compilation alone
is not guest isolation evidence. The host-shims descriptor regression preserves
rejection of group/other-writable locks. Repeat native boot with umask `0002`.
The cache bound has a unit test in `lib/runner/vm.rs`
(`host_shared_mounts_bound_the_guest_cache_and_never_lengthen_it`), which this
workspace does not execute (vendored crates are not workspace members); its
guest-visible effect is covered by the `exec::git_index::*` guest tests, which
remain to be run on Apple Silicon and Linux x86_64 KVM.

Removal gate: a pinned upstream runner must request private kernel memory on
x86_64 and create private lifecycle locks independently of umask; Linux KVM
concurrent boot and optimized artifact suites must pass with umask `0002`. The
cache bound can be dropped when upstream bounds or invalidates the guest cache
for host bind mounts and the `exec::git_index::*` guest tests pass without it.

Archive fidelity: applying upstream.diff reproduces every published source
file; PATCH.md, upstream.diff and LICENSE are the recorded additions.

## December 2026 compatibility migration

Replace abandoned dependency boundaries with maintained `awman-time` (time and
jiff), `bincode-next`, and `tar` where used by this crate. Preserve existing
runtime versions, persisted formats, and carried patches. Timestamp JSON/SQL,
historical snapshot bytes, bounded codec failures and tar streaming contracts
are covered by the workspace compatibility suites. Existing runtime and Git
index integrity changes remain in this complete patch.

Published crate SHA-256 (unchanged): `b9748ae73d3b183f52f13bf1c41fe216268978ff24fbd8a3a628f14cf8cc874e`.
Current complete `upstream.diff` SHA-256: `fa281603678b60af1d5cb13522a2483fa5fd577bb5b40f262bc0d59d16ca0651`.
Removal: adopt equivalent maintained upstream dependencies with historical-byte,
database, archive and carried-patch regression coverage.
