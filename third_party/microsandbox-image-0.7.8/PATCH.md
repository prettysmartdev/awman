# Maintained dependency migration

Source: published microsandbox-image 0.7.8, downloaded from
https://static.crates.io/crates/microsandbox-image/microsandbox-image-0.7.8.crate .
Published archive SHA-256: `8f69f04b92be854059d72d94a598b036cc1be6084bbeeb313052e2e64995788d`.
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

Current complete `upstream.diff` SHA-256: `e76c9852b316978b5e9d125542a49938ea20f0f14df40c18cc0c4dccf7b0157e`.
Published crate SHA-256 (unchanged): `8f69f04b92be854059d72d94a598b036cc1be6084bbeeb313052e2e64995788d`.
Removal: adopt equivalent maintained upstream dependencies with historical-byte,
database, archive and carried-patch regression coverage.
