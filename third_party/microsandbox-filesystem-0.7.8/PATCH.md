# Current patch and carried provenance

The final compatibility-migration section records the current complete patch
hash and reproduction instructions. The original carried-patch provenance
below is historical: its scope and patch hashes describe the baseline before
this dependency migration. Its runtime and security fixes remain included.

## Original carried patch

Published crate: `microsandbox-filesystem 0.7.8`, archive SHA-256
`e890749fd6c87b7966865a4f7a0add888926adce222fdd4525eb64e047fee30b`.
Upstream revision: `7b7b9dc89e9a1c77801918f7833c3381d1754579` (`crates/filesystem`).
The manifest declares Apache-2.0; `LICENSE` carries the same Apache-2.0 license text
from the upstream repository at the revision above, SHA-256 `a276ca3381fefb9cde42fccae847856085c76027557d62eee83f057eb6c53433`. Neither published filesystem crate includes a LICENSE file.

Apply `patch -p1 < upstream.diff` to the published crate. The patch has SHA-256
`6890ab06119012cdb407c4aa45c7a25b2fb5b3d0f28c0db4a0b9e4f89112c8ed`
and carries three independent changes: the build input (`build.rs`), stale
guest identity handling (`lib/backends/shared/platform.rs`,
`lib/backends/shared/inode_table.rs`, `lib/backends/passthroughfs/unix/inode.rs`
and the two `InodeData` constructors in `unix/mod.rs` and `unix/mobility.rs`,
including birth-time capture during restore)
and the create rollback
(`lib/backends/passthroughfs/unix/create_ops.rs`), with their tests under
`lib/backends/passthroughfs/unix/tests/`. No other upstream source is changed.
`upstream.diff` is the verbatim `diff -u` of each changed, added or removed source file
against the published crate, in path order, labelled `a/<path>` and `b/<path>`.

## 1. Target-aware guest-agent build input (`build.rs`)

The unpatched upstream `build.rs` SHA-256 is
`22a3297cdb5f9261960b8b24867cfa5fcf80c28d122217ebc68122ae6291e390`; patched
`build.rs` SHA-256 is
`b517cd7532576194f00f30e73fdb00ad9e3dcfc200a8cf33127c9d84f036f77e`.
This hunk is byte-identical to the previous 0.7.2 carried diff (also recorded in the WI 0121 closure source hashes).

When `MSB_EMBED_ARTIFACTS_ROOT` is set, the build script selects
`<root>/<CARGO_CFG_TARGET_ARCH>/agentd`, validates it for the target, and stages it.
The existing `MSB_EMBED_ARTIFACTS_DIR` single-directory input and workspace-local
or download paths continue to work when the root variable is unset. The root lookup
is the awman target-aware guest-agent input; it does not enable host-bundle extraction.

Verification: workspace builtin builds and `make test-builtin` exercise target-aware agent staging; `tools/msb-payloads/verify.sh` verifies the selected Linux ARM64 bytes. Native Darwin/x86_64 gates remain unpassed.

Removal gate: pin an upstream release with equivalent architecture-aware `MSB_EMBED_ARTIFACTS_ROOT` handling, then pass payload verification, clean builtin builds and native guest/artifact tests before dropping this patch.

## 2. A replaced host object is a stale handle, not a missing file (WI 0155)

Files: `lib/backends/shared/platform.rs` (`estale()`),
`lib/backends/shared/inode_table.rs` (`InodeData::birth`),
`lib/backends/passthroughfs/unix/inode.rs`, the `InodeData` constructors in
`lib/backends/passthroughfs/unix/mod.rs` and `unix/mobility.rs`, test
`lib/backends/passthroughfs/unix/tests/test_host_replacement.rs`.

Defect. The guest kernel caches a directory entry for `entry_timeout` and keeps
addressing the object by its node id without a new LOOKUP. A host writer that
publishes by `rename(2)` — Git's `index.lock` → `index` — changes which object
the name denotes underneath that node id. The backend then answered `ENOENT`
for the cached node id although the pathname existed:

- Linux (`get_inode_fd_linux`): each recorded name is reopened beneath the
  export root and its identity compared; a replacement fails the comparison and
  fell through to `ENOENT`.
- macOS (`get_inode_fd`, `open_inode_fd`, `stat_inode`): the node is reopened
  as `/.vol/<dev>/<ino>`; the replaced inode no longer exists and the `ENOENT`
  was returned as is.

Git accepts a missing index as an empty one, so the guest reported every
tracked file as deleted and untracked.

Change. The backend now answers `ESTALE` (Linux errno 116) in exactly that
case. The guest VFS reacts to `ESTALE` by repeating the path walk with
`LOOKUP_REVAL`; FUSE then sends a fresh LOOKUP for the name relative to its
parent and adopts the object that is there now.

- Linux: `ESTALE` only when a recorded name still resolves beneath the export
  root but to a different object. When no recorded name resolves at all the
  answer stays `ENOENT`; a host-side error on the way (`EACCES`, `EMFILE`,
  `EIO`, …) is preferred over both, including a failed identity `statx`.
- macOS: no name is recorded for a node. `ENOENT` from the `/.vol` identity
  path with no `unlinked_fd` pin (a guest-side unlink always leaves one on a
  tracked inode) means the host removed the object; it becomes `ESTALE`. A real
  deletion is then reported as `ENOENT` by the guest's own re-LOOKUP. All other
  errors and the pinned open-after-unlink path are unchanged.

Rejected alternatives. Retaining a descriptor for every looked-up inode and
serving it would return the old object's bytes and lose newer host state (for
an index, newer staging). Re-pointing the existing node id at the new object
inside the backend (when the host identity differs) would change an inode's identity underneath the guest's page
and attribute caches. Zero cache timeouts would hide the defect at the cost of
a guest/host round trip on every `stat`, and would leave the wrong error in
place.

Confinement. The change selects an error code and records one more identity
attribute from a `statx` call that was already made. No new open, path or
descriptor is introduced: name resolution still goes through
`secure_open_path_linux` (`openat2` `RESOLVE_BENEATH`, `O_NOFOLLOW`, validated
components) and the identity comparison is only made stricter (birth time, below);
on macOS the `/.vol`
reopen flags are unchanged. For detected Linux namespace replacement, the old object is not reopened
for a new open. A handle that was already open keeps reading the object it
opened. This does not prove macOS freshness when another hard-link alias survives;
see the qualification limits below.

Inode-number reuse (Linux). The table identity is `(inode, device, mount id)`,
and host file systems reuse inode numbers: after two replacements the object at
the name can carry the number of the one the guest cached. Validating by number
alone would then serve the newer object under the old node id while the guest
still used the size it remembered for the old one (for an index: a truncated or
over-long read and a checksum failure). LOOKUP therefore also records the
object's birth time (`STATX_BTIME`, from the `statx` call it already makes), and
the reopen compares it. Same number but another birth time is reported `ESTALE`
on every request through the old node. A fresh LOOKUP allocates a new guest
node; the old node and dependent anchors live until FORGET. If any recorded Linux alias was replaced (or disappeared while another
alias survives), the node is permanently marked namespace-stale: OPEN does
not carry the name the guest used, so following a surviving backup hard link
could serve obsolete index bytes. Fresh LOOKUP allocates a new node even for
the surviving host object. Retiring its
alternate-key mapping cannot remove the replacement's mapping when the old
node is forgotten. Neither an error response nor a concurrent request can
adopt the replacement underneath the guest's cached pages/attributes. Restore
records birth time from its validated descriptor too. A host file system
without birth time, or reuse within one timestamp tick, remains indistinguishable
by this scheme. Birth time is an integrity discriminator, not a security token.

Qualification limits. macOS still reopens admitted device/inode
identities via /.vol, without checking the name. A surviving hard link can
therefore still expose old bytes until pathname revalidation. Behavior with an old open
descriptor and a host replacement must be tested natively. The Linux
component-by-component resolver pins each traversed directory; it is not a
proof of whole-path containment during a host-assisted move outside the
export. No new path or host authority is added by this patch. These inherited
limits must not be presented as certified guest coherence or confinement.

Verification: `test_host_replacement` (lookup → host atomic replacement →
access through the cached node id, for OPEN, GETATTR and a replaced parent
directory; repeated replacement; unchanged `ENOENT`/`EACCES`/open-after-unlink
semantics; no symlink escape; two replacements in a row; the birth-time rule
repeated stale answers until a new node is looked up; surviving hard-link
alias retirement) fails with `ENOENT` against the published source
and passes with the patch on Linux aarch64. The macOS branch and its test are
type-checked for `aarch64-apple-darwin` only; native macOS execution and the
guest suites `exec::git_index::*` remain to be run on Apple Silicon and Linux
x86_64 KVM.

Removal gate: an upstream release that reports a host-replaced object as
`ESTALE` (or invalidates the guest entry) on both Unix hosts, with
`test_host_replacement` and the `exec::git_index::*` guest tests passing.

## 3. Failed regular-file CREATE never unlinks the shared name (WI 0155)

Files: `lib/backends/passthroughfs/unix/create_ops.rs`, tests in
`lib/backends/passthroughfs/unix/tests/test_create_ops.rs` and the failure cleanup
contract in `create_ops.rs`.

Defect. `do_create` opened the name with `O_CREAT` but without `O_EXCL` unless
the guest asked for it, and on a failed metadata update (`fchmod` mirror or
override xattr) unlinked the name. When the name already existed — a file the
host or another guest had just published, which this guest had not looked up
yet — the rollback deleted that file.

Change. Failure closes the descriptor and returns the original metadata
error without unlinking the pathname. Exclusive creation followed by an
identity check is insufficient: a host rename between the check and unlink
still deletes the replacement. There is no portable unlink-if-inode operation.
Consequently a failed CREATE can leave an incomplete new file, which must be
reported to the caller rather than cleaned up unsafely. O_NOFOLLOW, O_EXCL
when requested, and successful CREATE metadata behavior are unchanged.

This is independent of change 2 and is not the cause of the missing-index
report: Git's own publication uses an exclusive lock file and `rename`.

Verification: `test_create_failure_keeps_preexisting_host_file` fails against
the published source (the host file is deleted) and passes with the patch;
`test_create_without_excl_opens_existing_file`,
`test_create_excl_on_existing_file_is_eexist_and_keeps_it` and
`test_create_excl_on_free_name_creates` pin the surrounding behavior.

Removal gate: an upstream release whose CREATE rollback cannot remove a
pre-existing name, with the tests above passing.

Archive fidelity: the unused published `Cargo.toml.orig` is omitted from the
vendored tree; `upstream.diff` records that deletion as well as every source
change. Applying the patch reproduces all files other than these patch notes,
the patch itself, and the separately recorded LICENSE addition.

## December 2026 compatibility migration

Replace abandoned dependency boundaries with maintained `awman-time` (time and
jiff), `bincode-next`, and `tar` where used by this crate. Preserve existing
runtime versions, persisted formats, and carried patches. Timestamp JSON/SQL,
historical snapshot bytes, bounded codec failures and tar streaming contracts
are covered by the workspace compatibility suites. Existing runtime and Git
index integrity changes remain in this complete patch.

Published crate SHA-256 (unchanged): `e890749fd6c87b7966865a4f7a0add888926adce222fdd4525eb64e047fee30b`.
Current complete `upstream.diff` SHA-256: `8c8fef3bafc2450fc01d71a11ad5894a2de0785f11f44aee0162a316498f6fc4`.
Removal: adopt equivalent maintained upstream dependencies with historical-byte,
database, archive and carried-patch regression coverage.
