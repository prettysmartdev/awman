# Maintained dependency migration

Source: published microsandbox-protocol 0.7.8, downloaded from
https://static.crates.io/crates/microsandbox-protocol/microsandbox-protocol-0.7.8.crate .
Published archive SHA-256: `473276c003c7ae7a40a54f20d2c33e22061a6a812e26370a49e6c1290c6fc137`.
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

Published crate SHA-256 (unchanged): `473276c003c7ae7a40a54f20d2c33e22061a6a812e26370a49e6c1290c6fc137`.
Current complete `upstream.diff` SHA-256: `e4fdbfd9fbabc3829ce04cb3aec8bad729190b0f5ad4250571253e8fc54b1b5a`.
Removal: adopt equivalent maintained upstream dependencies with historical-byte,
database, archive and carried-patch regression coverage.
