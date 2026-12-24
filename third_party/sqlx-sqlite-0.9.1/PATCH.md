# SQL timestamp compatibility

Published crate: `sqlx-sqlite-0.9.1`, SHA-256 `88b6b78a34ddcb1db4046d462db8f79cee811019d7297b99fca8fac5de26672e`.
License: MIT OR Apache-2.0, unchanged published license files.

`src/connection/deserialize.rs` also strips three upstream trailing whitespace
lines for repository hygiene. The behavioral change is confined to
`src/types/time.rs`. Encode `PrimitiveDateTime` with the catalog's
historical SQLx chrono format: `YYYY-MM-DD HH:MM:SS`, with 0/3/6/9 fractional
digits. Keep the upstream maintained parser, SQL type, and all other codecs.
The builtin dependency compatibility test reads historical whole-second,
pre-epoch and subsecond values, then requires byte-identical writes.

Apply `patch -p1 < upstream.diff` to the checksum-verified published archive.
Removal: an upstream equivalent or a reviewed database-format migration.

## December 2026 compatibility migration

Replace abandoned dependency boundaries with maintained `awman-time` (time and
jiff), `bincode-next`, and `tar` where used by this crate. Preserve existing
runtime versions, persisted formats, and carried patches. Timestamp JSON/SQL,
historical snapshot bytes, bounded codec failures and tar streaming contracts
are covered by the workspace compatibility suites. Existing runtime and Git
index integrity changes remain in this complete patch.

Published crate SHA-256 (unchanged): `88b6b78a34ddcb1db4046d462db8f79cee811019d7297b99fca8fac5de26672e`.
Current complete `upstream.diff` SHA-256: `5e260f97af6e80222801fff7fe1c98fa6f445ce9d36c0f649e89dc1bb916f667`.
Removal: adopt equivalent maintained upstream dependencies with historical-byte,
database, archive and carried-patch regression coverage.
