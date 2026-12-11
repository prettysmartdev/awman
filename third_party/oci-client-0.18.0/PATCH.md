# Maintained dependency migration

Source: published oci-client 0.18.0, downloaded from
https://static.crates.io/crates/oci-client/oci-client-0.18.0.crate .
Published archive SHA-256: `ddc7848d781053285280fcd35aab24c9c0a677e26db4aa4209bd5db57467de0f`.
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

Current complete `upstream.diff` SHA-256: `5409ef2c6364cdc833513edeb3aa55ba71c74357152976ed1a882a1eb04f185b`.
Published crate SHA-256 (unchanged): `ddc7848d781053285280fcd35aab24c9c0a677e26db4aa4209bd5db57467de0f`.
Removal: adopt equivalent maintained upstream dependencies with historical-byte,
database, archive and carried-patch regression coverage.
