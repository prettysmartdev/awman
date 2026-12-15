# Embedded runtime notices and source obligations

The embedded Linux kernel and guest agent come from Microsandbox v0.7.8
(`7b7b9dc89e9a1c77801918f7833c3381d1754579`). Its libkrun revision is
`b35c7e118d7a1e48c8fad103b258e64ff5c49147`; the release's libkrunfw submodule is
`21f169f7e94798c8916315f8ac6f5999d5b88566` (Linux 6.12.111).
The kernel is GPL-2.0. Distributors must provide the corresponding source,
kernel configuration and any required source offer for this exact kernel.
The release inputs, checksums and extraction process are recorded in
[manifest.toml](third_party/msb-payloads/manifest.toml) and
[the payload tools](tools/msb-payloads/). Source is identified by the immutable
[Microsandbox revision](https://github.com/superradcompany/microsandbox/tree/7b7b9dc89e9a1c77801918f7833c3381d1754579)
and [libkrunfw revision](https://github.com/superradcompany/libkrunfw/tree/21f169f7e94798c8916315f8ac6f5999d5b88566).
Unverified target records are not release acceptance evidence.

The original five carried runtime patches are retained, listed in [third_party/README.md](third_party/README.md):
[SDK](third_party/microsandbox-0.7.8/PATCH.md),
[filesystem](third_party/microsandbox-filesystem-0.7.8/PATCH.md),
[network](third_party/microsandbox-network-0.7.8/PATCH.md),
[runtime](third_party/microsandbox-runtime-0.7.8/PATCH.md),
and
[types](third_party/microsandbox-types-0.7.8/PATCH.md) (all Apache-2.0).
Their original license texts are retained in those directories.
`msb_krun =0.1.41` is an unmodified Apache-2.0 registry dependency with
`static-krunfw`, not a carried patch.

Current Linux builds use upstream's pure Rust `caps` capability implementation;
they do not link libcap-ng. The historical libcap-ng source pipeline is retained
only for the standalone 0.7.2 compatibility probe. It is not a distribution input
or a prerequisite of current builtin builds.

The executable also uses ordinary host ABI libraries and macOS system frameworks.

## Maintained dependency compatibility patches (December 2026)

These published source trees retain their original licenses and versions. Each
`PATCH.md` records the archive checksum, complete patch checksum and removal
condition. The changes replace the abandoned dependency implementations; they do
not copy or rename those implementations to avoid advisory detection.

- `third_party/microsandbox-cli-0.7.8`: timestamp API and SQL time backend.
- `third_party/microsandbox-db-0.7.8`: persisted entity timestamps use SQL time types.
- `third_party/microsandbox-image-0.7.8`: maintained tar parser and timestamp API.
- `third_party/microsandbox-metrics-0.7.8`: timestamp API.
- `third_party/microsandbox-protocol-0.7.8`: wire-compatible timestamp API.
- `third_party/msb_krun_devices-0.1.41`: compatible maintained snapshot codec.
- `third_party/msb_krun_vmm-0.1.41`: compatible maintained snapshot codec.
- `third_party/oci-client-0.18.0`: timestamp API.
- `third_party/sea-orm-migration-2.0.4`: explicit maintained time features,
  preserving the other default features and schema-sync behavior.

The five existing Microsandbox patches also carry the dependency migration.
`awman-time` is original project code backed by maintained `time` and `jiff`;
its RFC3339 compatibility tests preserve existing wire and JSON values.
`bincode-next` retains its MIT/Apache-2.0 licensing. Legacy bincode 2.0.1 byte
vectors and the actual filesystem framing helper verify compatibility and bounds.

The pinned `sqlx-sqlite 0.9.1` tree additionally preserves the catalog's
historical SQL timestamp text (whole seconds or 3/6/9 fractional digits) when
using maintained `time` values. Its published archive and complete patch are
recorded in `third_party/sqlx-sqlite-0.9.1/PATCH.md`; builtin compatibility tests
require exact historical SQL bytes after decoding and writing.
