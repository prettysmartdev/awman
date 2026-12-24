# Maintained dependency migration

Source: published sea-orm-migration 2.0.4, downloaded from
https://static.crates.io/crates/sea-orm-migration/sea-orm-migration-2.0.4.crate .
Published archive SHA-256: `07970137dbbed6daf56a2429db349abfb68ed1c79206957c30d4a0e9ea808c08`.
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

Published crate SHA-256 (unchanged): `07970137dbbed6daf56a2429db349abfb68ed1c79206957c30d4a0e9ea808c08`.
Current complete `upstream.diff` SHA-256: `df4cf320f13f82949f5693388cb1e0d58bd98f5928032cdf61158ce56d758e07`.
Removal: adopt equivalent maintained upstream dependencies with historical-byte,
database, archive and carried-patch regression coverage.
