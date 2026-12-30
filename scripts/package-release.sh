#!/usr/bin/env bash
# Run on Ubuntu 24.04 x86_64 at the release tag.
set -euo pipefail
cd "$(dirname "$0")/.."
[[ $(uname -sm) == "Linux x86_64" ]]
version=$(git describe --tags --exact-match HEAD)
[[ "$version" =~ ^v[0-9]+\.[0-9]+\.[0-9]+$ ]]
git diff --exit-code HEAD -- Cargo.toml Cargo.lock crates viewer
cargo build --locked --release -p vanta -p vanta-node -p vanta-ctl
bin="${CARGO_TARGET_DIR:-target}/release"
[[ "$("$bin/vanta" --version)" == "vanta ${version#v}" ]]
out="dist/$version"
mkdir -p "$out"
asset="vanta-$version-linux-x86_64.tar.gz"
tar --mtime="@$(git log -1 --format=%ct)" --owner=0 --group=0 --numeric-owner \
    -czf "$out/$asset" -C "$bin" vanta vanta-node vanta-ctl
digest=$(sha256sum "$out/$asset" | cut -d' ' -f1)
sed -e "s/@VERSION@/$version/g" -e "s/@SHA256@/$digest/g" scripts/install.sh.in > "$out/install.sh"
(cd "$out" && sha256sum "$asset" install.sh > SHA256SUMS)
