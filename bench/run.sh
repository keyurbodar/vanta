#!/usr/bin/env bash
set -euo pipefail

export PATH="$HOME/.cargo/bin:$PATH"
export CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-$HOME/.cache/vanta-target}"
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT"

echo "=== Vanta Rust Verification & Benchmark Suite ==="
echo "Host: $(uname -srm) | CPUs: $(nproc) | Load: $(uptime)"
echo "Rust: $(rustc --version) | Cargo: $(cargo --version)"
echo ""

echo "--- 1. Format & Strict Clippy ---"
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings

echo "--- 2. Full Test Suite (Release) ---"
cargo test --workspace --release

echo "--- 3. Divan Benchmarks ---"
cargo bench --workspace
