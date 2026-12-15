# Maintained dependency migration

Source: published microsandbox-metrics 0.7.8, downloaded from
https://static.crates.io/crates/microsandbox-metrics/microsandbox-metrics-0.7.8.crate .
Published archive SHA-256: `5ccf6d2210fb4be27639512c010c4d68c8f4af736bc871e62b88edba5e3e5839`.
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

Published crate SHA-256 (unchanged): `5ccf6d2210fb4be27639512c010c4d68c8f4af736bc871e62b88edba5e3e5839`.
Current complete `upstream.diff` SHA-256: `318b27e64b22cebf0fd6483a9b618fd809e33f05bad32f37308cbec55a534c41`.
Removal: adopt equivalent maintained upstream dependencies with historical-byte,
database, archive and carried-patch regression coverage.
