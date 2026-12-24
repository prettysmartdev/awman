# Maintained dependency migration

Source: published microsandbox-image 0.7.8, downloaded from
https://static.crates.io/crates/microsandbox-image/microsandbox-image-0.7.8.crate .
Published archive SHA-256: `8f69f04b92be854059d72d94a598b036cc1be6084bbeeb313052e2e64995788d`.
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

Published crate SHA-256 (unchanged): `8f69f04b92be854059d72d94a598b036cc1be6084bbeeb313052e2e64995788d`.
Current complete `upstream.diff` SHA-256: `6c53ef003c90fe5abda8009612f9b3b3a0b621f7675825d92b30c6bf46afedc0`.
Removal: adopt equivalent maintained upstream dependencies with historical-byte,
database, archive and carried-patch regression coverage.
