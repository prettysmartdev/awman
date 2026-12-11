# Maintained dependency migration

Source: published microsandbox-metrics 0.7.8, downloaded from
https://static.crates.io/crates/microsandbox-metrics/microsandbox-metrics-0.7.8.crate .
Published archive SHA-256: `5ccf6d2210fb4be27639512c010c4d68c8f4af736bc871e62b88edba5e3e5839`.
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

Current complete `upstream.diff` SHA-256: `604f1f455bc536f35e82c67dab82984759a74b7c156054fcdfc1172f4bd8fa3d`.
Published crate SHA-256 (unchanged): `5ccf6d2210fb4be27639512c010c4d68c8f4af736bc871e62b88edba5e3e5839`.
Removal: adopt equivalent maintained upstream dependencies with historical-byte,
database, archive and carried-patch regression coverage.
