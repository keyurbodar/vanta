#!/usr/bin/env bash
# Smoke-test a packaged release without making a network request.
set -euo pipefail
cd "${1:?Pass the release directory containing install.sh and SHA256SUMS}"
sha256sum -c SHA256SUMS
work=$(mktemp -d)
trap 'rm -rf -- "$work"' EXIT
export LC_ALL=C
unset VANTA_INSTALL_DIR
export HOME="$work/home"
export PATH="$work:$PATH"
cat > "$work/curl" <<'CURL'
#!/bin/sh
set -eu
while [ "$1" != "-o" ]; do
    case "$1" in
        https://github.com/keyurbodar/vanta/releases/download/*) asset=${1##*/} ;;
    esac
    shift
done
cp "$asset" "$2"
if [ "${CORRUPT:-}" = yes ]; then printf 'corrupt' >> "$2"; fi
CURL
chmod +x "$work/curl"
if CORRUPT=yes sh install.sh > "$work/check.log" 2>&1; then
    echo "A corrupted archive was accepted" >&2
    exit 1
fi
grep -q 'FAILED' "$work/check.log"
test ! -e "$HOME/.local/bin"
mkdir "$work/original"
tar -xzf vanta-*-linux-x86_64.tar.gz -C "$work/original"
for destination in "$HOME/.local/bin" "$work/custom bin"; do
    if [[ "$destination" == "$HOME/.local/bin" ]]; then
        sh install.sh
    else
        VANTA_INSTALL_DIR="$destination" sh install.sh
    fi
    for cmd in vanta vanta-node vanta-ctl; do
        cmp "$work/original/$cmd" "$destination/$cmd"
        "$destination/$cmd" --help >/dev/null
    done
done
