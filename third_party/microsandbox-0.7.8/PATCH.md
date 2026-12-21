# Current patch and carried provenance

The final compatibility-migration section records the current complete patch
hash and reproduction instructions. The original carried-patch provenance
below is historical: its scope and patch hashes describe the baseline before
this dependency migration. Its runtime and security fixes remain included.

## Original carried patch

Published crate: `microsandbox 0.7.8`, SHA-256 `d4e2876d9ac789a99f9c7641be568ee8996d78eeebd19aa524aa2662273b3e44`; upstream Microsandbox tag revision `7b7b9dc89e9a1c77801918f7833c3381d1754579`. The crate manifest declares Apache-2.0; `LICENSE` is the Apache-2.0 text from that upstream revision (SHA-256 `a276ca3381fefb9cde42fccae847856085c76027557d62eee83f057eb6c53433`).

`upstream.diff` (SHA-256 `196167178dc241f18d15aa55ed0abb76e67565a181dbf6e3a319afa46c441e42`) adds `LocalBackendBuilder::build_lazy_isolated` and a regression test for both user and managed config layers. It uses `BackendConfig::new` and `prepare_for_local_backend` to merge built-in defaults and explicit builder values without loading user or managed config files. As in the previous patch, runtime paths registered through the SDK and supported environment overrides are still layered by the SDK; embedders that must ignore those variables reject them before construction. Compared with 0.7.2, the 0.7.8 builder API returns `MicrosandboxResult<LocalBackend>` because configuration validation is now fallible. Reproduce with `patch -p1 < upstream.diff` against the published crate.

No semantic conflict with 0.7.8 was found: the method follows its current `BackendConfig` construction path, preserves validation, and deliberately supplies an empty managed layer. The behavior has not landed upstream as of revision `7b7b9dc89e9a1c77801918f7833c3381d1754579`.

Verification: the workspace builtin build and `make test-builtin` compile the adopted crate. `tools/test-msb-isolated-builder.sh` runs the in-crate regression in a disposable copy, omitting only an unrelated live test whose `test_utils` macro is absent from the published crate. The in-crate regression `isolated_builder_ignores_hostile_user_and_managed_files` proves both config layers are skipped while ordinary `build_lazy` rejects the same hostile files. Awman's `isolated_sdk_constructor_ignores_explicit_config_and_keeps_builder_values` and hostile-config integration tests cover the embedding boundary (see tests in `src/engine/container/builtin/msb_driver.rs`).

Tokio decision: retain upstream's deprecated safe `AsyncFd::new` calls. Do not restore undocumented unsafe edits from the older tree; unsafe integration remains confined to awman-host-shims.

Removal gate: a pinned upstream SDK release must provide equivalent isolated-builder semantics, and hostile user/managed config, installed-runtime coexistence, native boot and final-artifact gates must pass.

## December 2026 compatibility migration

Replace abandoned dependency boundaries with maintained `awman-time` (time and
jiff), `bincode-next`, and `tar` where used by this crate. Preserve existing
runtime versions, persisted formats, and carried patches. Timestamp JSON/SQL,
historical snapshot bytes, bounded codec failures and tar streaming contracts
are covered by the workspace compatibility suites. Existing runtime and Git
index integrity changes remain in this complete patch.

Published crate SHA-256 (unchanged): `d4e2876d9ac789a99f9c7641be568ee8996d78eeebd19aa524aa2662273b3e44`.
Current complete `upstream.diff` SHA-256: `4e21f8f1947b65781822f4420e5b5697e9dfbfd5e63f15c0b6aeba44047c6b66`.
Removal: adopt equivalent maintained upstream dependencies with historical-byte,
database, archive and carried-patch regression coverage.
