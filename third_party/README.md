# Owned dependency patches for WI 0119, WI 0120 and WI 0121

All sources come from immutable published crates. Their `PATCH.md` files record archive hashes, original licenses, exact `upstream.diff`, rationale and removal gates. Reproduce a patch by downloading the named `.crate` from `https://static.crates.io/crates/<name>/<name>-<version>.crate`, verifying SHA256, extracting it, and applying `patch -p1 < upstream.diff` in the extracted crate root. Root `Cargo.toml` selects these sources through repository-relative `[patch.crates-io]` entries; `Cargo.lock` fixes the graph. No Cargo cache edits or mutable branches are part of the build.

| Patch | Purpose | Removal path |
|---|---|---|
| `microsandbox-filesystem-0.7.8` | Target-aware guest-agent build input (`MSB_EMBED_ARTIFACTS_ROOT/<target-arch>/agentd`); stale-handle reporting for host replacement and distinct guest identities after detected inode reuse; failed regular-file create never unlinks a shared name | Equivalent upstream build input API; upstream stale-handle reporting and safe create failure handling plus the host-replacement and guest Git index tests |
| `microsandbox-0.7.8` | Isolated local backend builder (`build_lazy_isolated`) that ignores installed Microsandbox config | Pinned upstream isolated builder plus hostile-config and native coexistence checks |
| `microsandbox-network-0.7.8` | Explicit visible-SNI enforcement without interception; exact DNS binding for suffix rules; guest host aliases `host.builtin.internal` and `host.awman.internal` | Equivalent pinned upstream option plus SDK-boundary and native guest network tests |
| `microsandbox-types-0.7.8` | Preserve `strict_sni` through local/cloud NetworkSpec conversions | Remove with network patch after configuration roundtrip and native tests |
| `microsandbox-runtime-0.7.8` | Private kernel memory for Linux x86_64 fresh boots, owner-only Unix lifecycle locks, and a one-second guest cache bound for host-shared directory mounts | Equivalent upstream runner plus native concurrent boot and optimized artifact acceptance with umask `0002`; upstream cache bound or invalidation for host bind mounts |

There is no `msb_krun` patch. WI 0120 removed the vendored `msb_krun-0.1.39` tree: awman depends on the published `msb_krun =0.1.41` (libkrun `b35c7e118d7a1e48c8fad103b258e64ff5c49147`) with its upstream `static-krunfw` feature and supplies the `krunfw_get_kernel` callback itself (`crates/awman-host-shims/src/kernel.rs`). Before the maintained-dependency migration below, five crate patches remained: four Microsandbox trees rebased from 0.7.2 onto published 0.7.8, and the Linux x86_64 runner patch against published 0.7.8.

The `sqlx-sqlite-0.9.0` patch (the `libsqlite3-sys` bound backport) was removed when awman moved to SQLx 0.9.1, which ships that bound upstream.

## Patch hashes

Microsandbox trees are published `0.7.8` crates from upstream revision `7b7b9dc89e9a1c77801918f7833c3381d1754579` (tag `v0.7.8`), Apache-2.0. Hashes below come from each tree's `PATCH.md` and match `sha256sum` of the files.

| Tree | Published crate SHA-256 | `upstream.diff` SHA-256 |
|---|---|---|
| `microsandbox-0.7.8` | `d4e2876d9ac789a99f9c7641be568ee8996d78eeebd19aa524aa2662273b3e44` | `4e21f8f1947b65781822f4420e5b5697e9dfbfd5e63f15c0b6aeba44047c6b66` |
| `microsandbox-filesystem-0.7.8` | `e890749fd6c87b7966865a4f7a0add888926adce222fdd4525eb64e047fee30b` | `8c8fef3bafc2450fc01d71a11ad5894a2de0785f11f44aee0162a316498f6fc4` |
| `microsandbox-network-0.7.8` | `9bfc80d59e60d46b44d19c60e3e9abe5c1b3b41c92cad739f661b752376902c2` | `5dbe1bbd4ee65adb2a518ded77e6737c87225dab1d4ad76a39b8c4538c17a665` |
| `microsandbox-types-0.7.8` | `74af7e859dcfb714bf612e7e27ad682aaedc946be419ace40e661d7e6ae74ba6` | `6993b8a40d5840893dd468dfe4e92e20c52cddd081ee6817bc5a658fbf9eac6e` |
| `microsandbox-runtime-0.7.8` | `b9748ae73d3b183f52f13bf1c41fe216268978ff24fbd8a3a628f14cf8cc874e` | `fa281603678b60af1d5cb13522a2483fa5fd577bb5b40f262bc0d59d16ca0651` |

The Apache-2.0 `LICENSE` in each Microsandbox tree has SHA-256 `a276ca3381fefb9cde42fccae847856085c76027557d62eee83f057eb6c53433`. See [network provenance and boundary](microsandbox-network-0.7.8/PATCH.md), [types provenance](microsandbox-types-0.7.8/PATCH.md), [SDK builder provenance](microsandbox-0.7.8/PATCH.md) and [filesystem provenance](microsandbox-filesystem-0.7.8/PATCH.md).

## Notes on the 0.7.8 rebase

- The `microsandbox` builder patch is adapted to 0.7.8's fallible `BackendConfig::new(...).prepare_for_local_backend(...)`, so `build_lazy_isolated` returns `MicrosandboxResult<LocalBackend>`. The behavior has not landed upstream as of `v0.7.8`.
- The network and types patches add `strict_sni: false` after the new `strict: true` defaults. `strict` itself is upstream's default in 0.7.8.
- The filesystem patch is still needed: published 0.7.8 handles only `MSB_EMBED_ARTIFACTS_DIR`. It also carries the host-replacement (`ESTALE`) and create-rollback fixes described in its `PATCH.md`.
- Tokio's `AsyncFd::new` deprecation warnings in the pristine 0.7.8 sources are kept. The unsafe edits an earlier carried tree made there were undocumented and were not carried forward.

## Payloads and native inputs

Kernel/guest agent release assets are pinned in `msb-payloads/manifest.toml` (Microsandbox `0.7.8`, libkrun `b35c7e118d7a1e48c8fad103b258e64ff5c49147`) and fetched natively with `tools/msb-payloads/`. The release's `vendor/libkrunfw` is `21f169f7e94798c8916315f8ac6f5999d5b88566` (Linux 6.12.111), so the kernel and guest agent changed from 0.7.2. The ARM64 kernel used by Darwin and Linux has SHA-256 `cf6cb036c7b40923588950cc8f80750617114243730668d6859216de4d52ee39`, 24,576,000 bytes, load/entry `0x80000000`. The Linux x86_64 kernel has SHA-256 `c09aba16346d3a72f0aa1728d444ce09a7d82f296716d2955ffe0012e2fc8864`, 21,561,344 bytes, load `0x1000000`, entry `0x1000123`. Payload byte verification is distinct from platform acceptance: Apple Silicon and Linux x86_64 have native acceptance paths; Linux ARM64 remains unreleased until KVM acceptance is recorded. Upstream 0.1.41 replaces `capng` with the pure Rust `caps` crate for capability changes in virtio-fs. Current builds do not link or require libcap-ng; `native/libcap-ng/` is retained solely for the historical 0.7.2 catalog probe.

## December 2026 maintained dependency migration

The existing runtime versions and carried patches remain pinned. Additional
published source trees listed in NOTICE.third-party.md replace abandoned chrono,
bincode and astral-tokio-tar boundaries with maintained implementations.
Each tree's PATCH.md records the original archive checksum and the current full
upstream.diff checksum, including prior patches. The hash table above records current complete hashes for the original five
trees; each additional tree records its current complete hash in PATCH.md. Timestamp JSON and wire precision are preserved by awman-time over
time and jiff; SQL entities use the maintained time backend. The snapshot codec
is verified against independent bincode 2.0.1 vectors with both configurations.
OCI tar parsing uses maintained tar with bounded asynchronous backpressure;
the snapshot writer retains its sparse-record transport and maintained headers.

The pinned `sqlx-sqlite 0.9.1` tree additionally preserves the catalog's
historical SQL timestamp text (whole seconds or 3/6/9 fractional digits) when
using maintained `time` values. Its published archive and complete patch are
recorded in `third_party/sqlx-sqlite-0.9.1/PATCH.md`; builtin compatibility tests
require exact historical SQL bytes after decoding and writing.
