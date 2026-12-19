# Maintained dependency migration

Source: published microsandbox-cli 0.7.8, downloaded from
https://static.crates.io/crates/microsandbox-cli/microsandbox-cli-0.7.8.crate .
Published archive SHA-256: `aa8a6f88f0e52db0e23d5a683df23d419f7dd23f9eedf9c4ac0ace63e87a9931`.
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

Published crate SHA-256 (unchanged): `aa8a6f88f0e52db0e23d5a683df23d419f7dd23f9eedf9c4ac0ace63e87a9931`.
Current complete `upstream.diff` SHA-256: `123d239a730cf7681a22017a5417ca2e8bd8a350b39dc5ef9eec29512fed84f6`.
Removal: adopt equivalent maintained upstream dependencies with historical-byte,
database, archive and carried-patch regression coverage.
