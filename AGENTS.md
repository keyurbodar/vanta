# AGENTS.md

Instructions for coding agents working in the Vanta repository.

## Repository Overview

Vanta is a Rust 2024 workspace (`22` crates, `3` binaries) with `#![forbid(unsafe_code)]` enforced at the workspace level.

### Binaries

- `crates/vanta`: CLI client (`vanta`), local auto-daemon (`~/.vanta/local-node.json`), doctor checks.
- `crates/vanta-node`: PID-1 node daemon (`vanta-node`), Chromium/CDP manager, 60 FPS H.264/Opus streaming, stealth, jailed FS/process runner, and `/v1/map`, `/v1/scrape`, `/v1/crawl`, `/v1/observe`, `/v1/act`, `/v1/extract`.
- `crates/vanta-ctl`: Control plane (`vanta-ctl`), mTLS QUIC mesh scheduler, SQLite persistence, signed live-view proxy, and 56-tool MCP server.

### Core Libraries

- `vanta-proto`: Shared error codes (`VantaError`), control modes, session/node wire types.
- `vanta-policy`: SSRF egress policy, DNS pinning, origin checks, read-only access rules.
- `vanta-cdp-wire`, `vanta-cdp-io`: Zero-alloc CDP framing, `CdpMux`, WebSocket client, screencast hub.
- `vanta-axtree`: Arena-based accessibility tree parser (`sonic-rs` SIMD JSON) and compact `@eN` formatter.
- `vanta-webrtc`: `X11Capture` (`XDamage` + `XShm`), `X11Input` (`XTest`), SIMD `yuv` dirty-rect YUV420, `X264Encoder`, `OpenH264Encoder`, `str0m` WebRTC peer/hub.
- `vanta-crawl`: SSRF-safe `/v1/map`, `/v1/scrape` (`dom_smoothie` + `htmd` + `pdf-extract`), and `/v1/crawl`.
- `vanta-engines`: Launch plans, warm browser pools, and engine probes.
- `vanta-flow-core`, `vanta-flow-io`: HAR-to-Flow redaction/templating and Tier-0 HTTP replay.
- `vanta-script`: Sandboxed Lua 5.4 (`mlua`) and JSON batch runner.
- `vanta-node-sys`: Jailed filesystem (`O_NOFOLLOW`), PGID/PTY process runner, PID-1 supervisor.
- `vanta-mesh`, `vanta-sched-core`, `vanta-store`, `vanta-vault`, `vanta-telemetry`, `vanta-viewer`, `vanta-mcp`.

## Hard Rules

1. Never add `unsafe` code. The workspace sets `unsafe_code = "forbid"`.
2. Never use `unwrap()` or `expect()` in production `src/` code. Return `Result<_, VantaError>`.
3. Never hardcode personal paths, IP addresses, or secrets in code or tests.
4. Keep `/s/{id}` chromeless by default. Any optional overlay UI must be gated behind `?ui=1` and injected via script so `vanta-viewer` bare-canvas invariants hold.
5. Keep all documentation concise, technical, and free of em dashes.

## Verification Commands

Run these before committing any change:

```bash
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace --release
```

For targeted iteration on the live streaming path:

```bash
cargo clippy -p vanta-webrtc -p vanta-viewer -p vanta-node --all-targets -- -D warnings
cargo test -p vanta-webrtc -p vanta-viewer -p vanta-crawl --release
```
