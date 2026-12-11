# Maintained dependency migration

Source: published msb_krun_devices 0.1.41, downloaded from
https://static.crates.io/crates/msb_krun_devices/msb_krun_devices-0.1.41.crate .
Published archive SHA-256: `b039a4c3e2f3b81abc15f4c761d249628fe7717259f32785869f7a8ffce50fe7`.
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

Current complete `upstream.diff` SHA-256: `c0ad666ad8f5a823af0512ff62733d3dfe8f4c3c6af7d2ee8370c6c4e453804e`.
Published crate SHA-256 (unchanged): `b039a4c3e2f3b81abc15f4c761d249628fe7717259f32785869f7a8ffce50fe7`.
Removal: adopt equivalent maintained upstream dependencies with historical-byte,
database, archive and carried-patch regression coverage.
