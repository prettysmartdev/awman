# Maintained dependency migration

Source: published microsandbox-protocol 0.7.8, downloaded from
https://static.crates.io/crates/microsandbox-protocol/microsandbox-protocol-0.7.8.crate .
Published archive SHA-256: `473276c003c7ae7a40a54f20d2c33e22061a6a812e26370a49e6c1290c6fc137`.
Original licenses and source files remain in this tree.

This narrow patch migrates the abandoned dependency boundary while retaining
its published runtime version. The full reproducible patch is `upstream.diff`.



## December 2026 compatibility migration

Use maintained `awman-time` (time + jiff) for timestamp handling and the
SeaORM/SQLx `time` backend for persisted naive SQL timestamps where applicable.
Use `bincode-next` for the same little-endian fixed/variable snapshot formats
where applicable. Filesystem encoding uses the direct bounded writer interface
so final write failures propagate. OCI tar ingestion uses the maintained `tar`
parser on a blocking worker with a bounded async channel; snapshot writing uses
its header codec, with the existing sparse transport retained.
No release/runtime version, schema number, database migration, security policy
or carried isolation patch is removed. See the root compatibility tests and
hosted gate results for verification and limits.

Current complete `upstream.diff` SHA-256: `e4fdbfd9fbabc3829ce04cb3aec8bad729190b0f5ad4250571253e8fc54b1b5a`.
Published crate SHA-256 (unchanged): `473276c003c7ae7a40a54f20d2c33e22061a6a812e26370a49e6c1290c6fc137`.
Removal: adopt equivalent maintained upstream dependencies with historical-byte,
database, archive and carried-patch regression coverage.
