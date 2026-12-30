# Vanta

Single-binary Rust runtime for AI web automation, live 60 FPS human-in-the-loop viewing, and multi-VPS fleet control.

![Vanta live session](docs/assets/vanta-live.png)

## Why Vanta

Most automation stacks bolt together Playwright, VNC or Neko, GStreamer, Python supervisors, and a separate scraping service. Vanta compiles the entire runtime into three small Rust binaries with zero garbage-collection pauses and zero capture CPU when nobody is watching.

| Capability | Details |
| :--- | :--- |
| **Live human view** | 60 FPS `libx264` with AVX-512/AVX2 SIMD dirty-rect YUV420, 48 kHz stereo Opus audio, 0 ms HTTPS WebCodecs fallback, and direct `str0m` WebRTC UDP. |
| **Atomic takeover** | Human clicks or `?ui=1` dock actions fence the agent in milliseconds with zero leaked CDP keystrokes. Server-enforced `?ro=1` read-only mode cannot be unlocked client-side. |
| **Agent primitives** | Compact `@e1` multi-frame AXTree snapshots (`sonic-rs` SIMD JSON), `/v1/observe`, `/v1/act`, `/v1/extract`, 62-tool MCP server (`rmcp`), and sandboxed Lua 5.4 batch scripts (`mlua`). |
| **Fetch, map, and crawl** | Built-in `vanta-crawl` engine: `/v1/map` (sitemaps + links), `/v1/scrape` (Readability + Markdown + PDF + auto Chrome escalation), `/v1/crawl`, `/v1/pdf`, and `/v1/screenshot`. |
| **Stealth and security** | `Page.addScriptToEvaluateOnNewDocument` fingerprint and Web Worker patches, `Sec-CH-UA` scrubbing, ad/media blocker, strict SSRF egress policy, jailed filesystem, PGID/PTY reaping, and AES-256-GCM encrypted vault. |
| **Multi-VPS fleet** | `vanta-ctl` coordinates remote `vanta-node` hosts over mTLS QUIC with warm browser pools, idle hibernation, and zero-compile binary push (`GET /v1/bootstrap/vanta-node`). |

## Binaries

| Binary | Role | Typical Size |
| :--- | :--- | ---: |
| `vanta` | CLI client with zero-config local daemon auto-start | ~14 MB |
| `vanta-node` | PID-1 sandbox host: Chromium/CDP, 60 FPS video/audio, stealth, and `vanta-crawl` | ~27 MB |
| `vanta-ctl` | Multi-VPS control plane, mTLS QUIC mesh, SQLite store, and MCP server | ~18 MB |

## Quick Start

### Install the prebuilt release (Ubuntu 24.04, x86_64)

Install Chrome or Chromium separately, then run the following commands.

```sh
sudo apt install libx264-164
curl -fsSL https://github.com/keyurbodar/vanta/releases/latest/download/install.sh | sh
export PATH="$HOME/.local/bin:$PATH"
vanta doctor
vanta open https://example.com
vanta snapshot -i
```

The [release](https://github.com/keyurbodar/vanta/releases/latest) includes all three binaries and SHA-256 checksums. The installer verifies the archive before writing to `~/.local/bin`. Set `VANTA_INSTALL_DIR` to choose another directory. Add that directory to your shell's PATH for future sessions. For live viewing, install Xvfb, PulseAudio, pulseaudio-utils and xclip.

### Build prerequisites (Ubuntu 24.04)

```bash
sudo apt-get update && sudo apt-get install -y \
  libx264-dev cmake pkg-config xvfb pulseaudio pulseaudio-utils xclip
```

### Build from source

```bash
cargo build --release -p vanta -p vanta-node -p vanta-ctl
```

If you built from source, add `$PWD/target/release` to your PATH.

### Run a Live Headful Node

```bash
export VANTA_API_TOKEN="$(openssl rand -hex 32)"
export VANTA_JWT_SECRET="$(openssl rand -hex 32)"
export PULSE_SINK="vanta_sink"

vanta-node serve \
  --engine chrome \
  --headful \
  --display :99 \
  --screen-size 1280x720 \
  --warm-pool-min 1 \
  --no-sandbox \
  --bind 127.0.0.1:10001
```

### Drive with CLI or HTTP

```bash
# Open a page and inspect interactive elements
vanta open https://news.ycombinator.com
vanta snapshot -i
vanta click @e3

# Stateless scrape to clean Markdown (0 Chrome RAM)
curl -X POST http://127.0.0.1:10001/v1/scrape \
  -H "Authorization: Bearer $VANTA_API_TOKEN" \
  -H "Content-Type: application/json" \
  -d '{"url":"https://news.ycombinator.com"}'

# Stagehand-style natural language action
curl -X POST http://127.0.0.1:10001/v1/act \
  -H "Authorization: Bearer $VANTA_API_TOKEN" \
  -H "Content-Type: application/json" \
  -d '{"session_id":"live","instruction":"click new"}'
```

Append `?ui=1` to any signed `/s/{id}` live-view URL to enable the slim bottom status dock (node/profile switcher, takeover toggle, audio toggle, FPS, RTT, CPU, and RAM).

## Dot-Directory Layout (`~/.vanta`)

Vanta stores all local runtime state, profiles, vault data, and VPS configuration under `~/.vanta` (override with `VANTA_HOME`):

```text
~/.vanta/
  local-node.json     # Auto-started local daemon address, PID, and 0600 tokens
  profiles/           # Persistent per-profile directories
  vault.db            # Encrypted credentials and portable session state
  mesh/               # mTLS certificates and pinned control-plane certs
```

## Documentation

- [Architecture](docs/architecture.md)
- [Benchmarks (v0.1.0)](docs/benchmarks.md)
- [HTTP and WebSocket API](docs/api.md)
- [CLI and Dot-Directory Reference](docs/cli.md)
- [Deployment (Docker, Multi-VPS, Unikraft)](docs/deployment.md)
- [Agent Skill](SKILL.md)
- [Contributing](CONTRIBUTING.md)

## License

Apache-2.0
