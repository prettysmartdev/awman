# Maintained dependency migration

Source: published microsandbox-cli 0.7.8, downloaded from
https://static.crates.io/crates/microsandbox-cli/microsandbox-cli-0.7.8.crate .
Published archive SHA-256: `aa8a6f88f0e52db0e23d5a683df23d419f7dd23f9eedf9c4ac0ace63e87a9931`.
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

Current complete `upstream.diff` SHA-256: `123d239a730cf7681a22017a5417ca2e8bd8a350b39dc5ef9eec29512fed84f6`.
Published crate SHA-256 (unchanged): `aa8a6f88f0e52db0e23d5a683df23d419f7dd23f9eedf9c4ac0ace63e87a9931`.
Removal: adopt equivalent maintained upstream dependencies with historical-byte,
database, archive and carried-patch regression coverage.
