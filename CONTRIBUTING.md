# Contributing to Vanta

Thanks for contributing to Vanta. Keep changes focused, tested, and easy to review.

## Local Setup

### Requirements

- Rust 1.85+ (edition 2024)
- Linux (Ubuntu 24.04 recommended for X11/Xvfb headful tests)
- System libraries:

```bash
sudo apt-get update && sudo apt-get install -y \
  libx264-dev cmake pkg-config xvfb pulseaudio pulseaudio-utils xclip
```

- Chromium or Google Chrome (set `VANTA_CHROME_BIN` if not on `PATH`).

## Development Workflow

```bash
# Format code
cargo fmt --all

# Lint with warnings denied
cargo clippy --workspace --all-targets -- -D warnings

# Run release test suite
cargo test --workspace --release

# Build all three release binaries
cargo build --release -p vanta -p vanta-node -p vanta-ctl
```

## Guidelines

- **No `unsafe`:** The workspace enforces `unsafe_code = "forbid"`.
- **No panics in library/daemon paths:** Handle errors with `VantaError` instead of `unwrap()`/`expect()`.
- **Test behavior, not internals:** Prefer integration tests against real loopback servers, real Xvfb, or real Chromium where feasible.
- **No hardcoded host paths or secrets:** Use `tempfile`, `VANTA_HOME`, and environment variables.
- **Clean commits:** Write short imperative commit messages (`feat(crawl): ...`, `fix(webrtc): ...`).
