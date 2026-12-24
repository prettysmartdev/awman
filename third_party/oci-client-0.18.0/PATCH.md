# Maintained dependency migration

Source: published oci-client 0.18.0, downloaded from
https://static.crates.io/crates/oci-client/oci-client-0.18.0.crate .
Published archive SHA-256: `ddc7848d781053285280fcd35aab24c9c0a677e26db4aa4209bd5db57467de0f`.
Original licenses and source files remain in this tree.

This narrow patch migrates the abandoned dependency boundary while retaining
its published runtime version. The full reproducible patch is `upstream.diff`.

## December 2026 compatibility migration

Replace abandoned dependency boundaries with maintained `awman-time` (time and
jiff), `bincode-next`, and `tar` where used by this crate. Preserve existing
runtime versions, persisted formats, and carried patches. Timestamp JSON/SQL,
historical snapshot bytes, bounded codec failures and tar streaming contracts
are covered by the workspace compatibility suites. Existing runtime and Git
index integrity changes remain in this complete patch.

Published crate SHA-256 (unchanged): `ddc7848d781053285280fcd35aab24c9c0a677e26db4aa4209bd5db57467de0f`.
Current complete `upstream.diff` SHA-256: `5409ef2c6364cdc833513edeb3aa55ba71c74357152976ed1a882a1eb04f185b`.
Removal: adopt equivalent maintained upstream dependencies with historical-byte,
database, archive and carried-patch regression coverage.
