#!/bin/sh
# Regenerate owned, deterministic platform archives. No registry or npm needed.
set -eu
cd "$(dirname "$0")"
fixture_tmp=$(mktemp -d)
trap 'rm -rf "$fixture_tmp"' EXIT HUP INT TERM
for platform in linux darwin; do
    package_root="$fixture_tmp/$platform/package"
    mkdir -p "$package_root/discovery"
    cat > "$package_root/package.json" <<EOF
{"name":"@awman/$platform-only","version":"1.0.0","os":["$platform"],"main":"index.js","bin":{"platform-$platform":"check.js"}}
EOF
    cat > "$package_root/index.js" <<EOF
if (process.platform !== '$platform') throw Error('wrong platform');
module.exports = '$platform';
EOF
    printf '#!/usr/bin/env node\n' > "$package_root/check.js"
    cat "$package_root/index.js" >> "$package_root/check.js"
    n=0
    while [ "$n" -lt 4096 ]; do
        filename=$(printf '%04d' "$n")
        printf 'module.exports = %s;\n' "$n" > "$package_root/discovery/$filename.js"
        n=$((n + 1))
    done
    chmod 755 "$package_root" "$package_root/discovery" "$package_root/check.js"
    chmod 644 "$package_root/package.json" "$package_root/index.js" "$package_root"/discovery/*.js
    tar --sort=name --format=ustar --mtime=@0 --owner=0 --group=0 --numeric-owner -C "$fixture_tmp/$platform" -cf "$fixture_tmp/$platform.tar" package
    gzip -n -9 -c "$fixture_tmp/$platform.tar" > "$platform-only-1.0.0.tgz"
done
cat > package.json <<'EOF'
{"name":"awman-workspace-offline","version":"1.0.0","private":true,"scripts":{"test":"node test.js","discovery":"node discovery.js"},"optionalDependencies":{"@awman/linux-only":"file:linux-only-1.0.0.tgz","@awman/darwin-only":"file:darwin-only-1.0.0.tgz"}}
EOF
linux_integrity=$(openssl dgst -sha512 -binary linux-only-1.0.0.tgz | openssl base64 -A)
darwin_integrity=$(openssl dgst -sha512 -binary darwin-only-1.0.0.tgz | openssl base64 -A)
cat > package-lock.json <<EOF
{"name":"awman-workspace-offline","version":"1.0.0","lockfileVersion":3,"requires":true,"packages":{"":{"name":"awman-workspace-offline","version":"1.0.0","optionalDependencies":{"@awman/linux-only":"file:linux-only-1.0.0.tgz","@awman/darwin-only":"file:darwin-only-1.0.0.tgz"}},"node_modules/@awman/linux-only":{"version":"1.0.0","resolved":"file:linux-only-1.0.0.tgz","integrity":"sha512-$linux_integrity","optional":true,"os":["linux"],"bin":{"platform-linux":"check.js"}},"node_modules/@awman/darwin-only":{"version":"1.0.0","resolved":"file:darwin-only-1.0.0.tgz","integrity":"sha512-$darwin_integrity","optional":true,"os":["darwin"],"bin":{"platform-darwin":"check.js"}}}}
EOF
sha256sum linux-only-1.0.0.tgz darwin-only-1.0.0.tgz package.json package-lock.json test.js discovery.js > MANIFEST.sha256
