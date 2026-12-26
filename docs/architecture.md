# Vanta Architecture

Vanta separates the **agent control plane** from the **human live-view media plane** inside one Rust binary (`vanta-node`), coordinated across multiple hosts by `vanta-ctl`.

## System Overview

```text
  AI Agent (CLI / MCP / HTTP / Lua)            Human Viewer (Browser)
               |                                         |
               v                                         v
         [ vanta-ctl ]  <---- mTLS QUIC Mesh ---->  [ vanta-node ]
         SQLite + Vault                             PID-1 Supervisor
         Session Scheduler                          +--------------------+
                                                    | Chrome (CDP / X11) |
                                                    | XDamage + XShm     |
                                                    | SIMD yuv + libx264 |
                                                    | PulseAudio + Opus  |
                                                    | ControlGate        |
                                                    +--------------------+
```

## Key Design Choices

### 1. Zero-CPU Unwatched Media Pipeline
When `viewer_count == 0`, X11 capture (`XDamage` + `XShm`), `libx264` encoding, and `parecord` Opus audio capture are completely stopped. The node stays idle at ~0% capture CPU.

### 2. Dual-Path 60 FPS Live View
- **WebRTC UDP (`str0m`):** Direct low-latency UDP media on `/s/{id}/rtc` when UDP ports (`--webrtc-udp-ports`) are reachable.
- **Instant HTTPS WebCodecs (`HBV1` + `HBA1`):** Opens in parallel on `/s/{id}/stream` with 0 ms wait. Packs `libx264` Annex-B NALUs (`HBV1`) and 20 ms 48 kHz stereo Opus audio (`HBA1`) over standard HTTPS/WSS, decoded by the browser's hardware `VideoDecoder` and `AudioDecoder`.
- **Decoupled writer task:** Outbound video/audio frames flush on a bounded `mpsc` channel with non-blocking `try_send`, so TCP backpressure never stalls mouse clicks, typing, or scrolling.

### 3. Atomic Human Takeover (`ControlGate`)
Every agent action checks `ControlGate` before touching Chrome. When a human clicks in the live view (or triggers takeover via API/dock), `ControlGate` fences the agent atomically, drains in-flight input, and refuses further agent actions with `human_takeover_active` until released. Read-only mode (`?ro=1`) is enforced server-side and cannot be unlocked by the client.

### 4. Multi-Tier Execution
- **Tier 0 (`vanta-crawl` / `vanta-flow-io`):** SSRF-checked HTTP scraping (`dom_smoothie` + `htmd` + `pdf-extract`), sitemap mapping, concurrent crawling, and deterministic HTTP flow replay with zero Chrome RAM.
- **Tier 1 (Headless / Headful Chrome over CDP):** Multi-frame stitched AXTree (`sonic-rs` SIMD JSON), stealth `Page.addScriptToEvaluateOnNewDocument` patches, ad/media blocking, and Lua 5.4 batch scripting.
