# Maintained dependency migration

Source: published msb_krun_devices 0.1.41, downloaded from
https://static.crates.io/crates/msb_krun_devices/msb_krun_devices-0.1.41.crate .
Published archive SHA-256: `b039a4c3e2f3b81abc15f4c761d249628fe7717259f32785869f7a8ffce50fe7`.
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

Published crate SHA-256 (unchanged): `b039a4c3e2f3b81abc15f4c761d249628fe7717259f32785869f7a8ffce50fe7`.
Current complete `upstream.diff` SHA-256: `c0ad666ad8f5a823af0512ff62733d3dfe8f4c3c6af7d2ee8370c6c4e453804e`.
Removal: adopt equivalent maintained upstream dependencies with historical-byte,
database, archive and carried-patch regression coverage.
