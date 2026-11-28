#!/usr/bin/env bash
# Explicit setup for minimal Debian containers without root access. Run through
# web-test-env.sh so setup and the gate resolve exactly the same tool cache.
set -euo pipefail
cd "$(dirname "$0")/.."
cache="$PWD/target/web-test-tools"

npm --prefix web ci --ignore-scripts
npm --prefix web/edge ci --ignore-scripts
npm --prefix web/e2e ci --ignore-scripts

export PLAYWRIGHT_BROWSERS_PATH="${PLAYWRIGHT_BROWSERS_PATH:-$cache/browsers}"
npm --prefix web/e2e exec -- playwright install chromium firefox

if [[ ${1:-} != --portable-linux ]]; then
    echo 'Browsers installed. System libraries must be installed in the image (playwright install --with-deps).'
    echo 'For a rootless Debian 12 container, use: make web/test-setup WEB_TEST_SETUP_ARGS=--portable-linux'
    exit 0
fi

# APT verifies repository metadata and package hashes as usual. Download and
# unpack into the checkout; do not install packages or run maintainer scripts.
source /etc/os-release
[[ "$ID:$VERSION_ID" == debian:12 ]] || { echo 'Portable browser libraries require Debian 12.' >&2; exit 1; }
runtime="$cache/linux"
mkdir -p "$runtime/lists/partial" "$runtime/archives/partial" "$runtime/root"
# APT_CONFIG rather than -o flags, so Playwright's own apt-get calls below
# read the same checkout-local package lists.
cat > "$runtime/apt.conf" <<APT
Dir::State::lists "$runtime/lists";
Dir::Cache::archives "$runtime/archives";
Debug::NoLocking "1";
APT
export APT_CONFIG="$runtime/apt.conf"
apt-get update
# Ask the pinned Playwright package which packages this host lacks, keeping the
# portable runtime aligned with the same browsers the gate actually executes.
# The dry run exits non-zero when anything is missing.
report=$(npm --prefix web/e2e exec -- playwright install-deps --dry-run chromium firefox) ||
    [[ $report == *'Missing system dependencies'* ]]
mapfile -t packages < <(sed -n 's/^  \([a-z0-9][a-z0-9+.-]*\)$/\1/p' <<<"$report")
packages+=(fonts-liberation fonts-noto-color-emoji)
apt-get --download-only --no-install-recommends -y install "${packages[@]}"
for package in "$runtime/archives/"*.deb; do
    dpkg-deb -x "$package" "$runtime/root"
done
cat > "$runtime/fonts.conf" <<'XML'
<?xml version="1.0"?>
<!DOCTYPE fontconfig SYSTEM "urn:fontconfig:fonts.dtd">
<fontconfig>
  <dir prefix="relative">root/usr/share/fonts</dir>
  <cachedir prefix="relative">font-cache</cachedir>
</fontconfig>
XML
