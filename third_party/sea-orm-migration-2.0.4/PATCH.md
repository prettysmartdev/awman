# Maintained dependency migration

Source: published sea-orm-migration 2.0.4, downloaded from
https://static.crates.io/crates/sea-orm-migration/sea-orm-migration-2.0.4.crate .
Published archive SHA-256: `07970137dbbed6daf56a2429db349abfb68ed1c79206957c30d4a0e9ea808c08`.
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

Current complete `upstream.diff` SHA-256: `df4cf320f13f82949f5693388cb1e0d58bd98f5928032cdf61158ce56d758e07`.
Published crate SHA-256 (unchanged): `07970137dbbed6daf56a2429db349abfb68ed1c79206957c30d4a0e9ea808c08`.
Removal: adopt equivalent maintained upstream dependencies with historical-byte,
database, archive and carried-patch regression coverage.
