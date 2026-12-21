# Maintained dependency migration

Source: published microsandbox-db 0.7.8, downloaded from
https://static.crates.io/crates/microsandbox-db/microsandbox-db-0.7.8.crate .
Published archive SHA-256: `4d5d330566b4d7531f29cacf6892f3232fe1e9eb3daf8550d98998f66e7c3094`.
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

Published crate SHA-256 (unchanged): `4d5d330566b4d7531f29cacf6892f3232fe1e9eb3daf8550d98998f66e7c3094`.
Current complete `upstream.diff` SHA-256: `c11164b3e4eeb6850c25b4989c9f324c0162fb39ee1100d333bd97f30b203993`.
Removal: adopt equivalent maintained upstream dependencies with historical-byte,
database, archive and carried-patch regression coverage.
