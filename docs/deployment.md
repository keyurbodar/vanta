# Deployment Guide

## 1. Single Linux VPS (Recommended)

Install runtime dependencies:

```bash
sudo apt-get update && sudo apt-get install -y \
  libx264-164 xvfb pulseaudio pulseaudio-utils xclip
```

Start `vanta-node` bound to loopback behind Caddy (or Nginx) with TLS:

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
  --warm-pool-max 4 \
  --webrtc-public-ip <YOUR_PUBLIC_IP> \
  --webrtc-udp-ports 40000-40049 \
  --allow-origin https://browser.example.com \
  --no-sandbox \
  --bind 127.0.0.1:10001
```

Optional: open UDP `40000-40049` on your host firewall for direct `str0m` WebRTC UDP. Even without UDP open, `/s/{id}` streams 60 FPS `libx264` + 48 kHz Opus over standard HTTPS/443 with zero TURN server.

## 2. Docker and Compose

Container images live in `images/`:

- `images/chrome-headful/Dockerfile`: Full Chrome + Xvfb + `libx264` + PulseAudio + `xclip` + `vanta-node --pid1`.
- `images/chrome-headless/Dockerfile`: Lean headless Chrome + `vanta-node --pid1`.
- `images/blood-browser/Dockerfile`: Minimal headless `blood-browser` + `vanta-node --pid1`.
- `images/vanta-ctl/Dockerfile`: Control plane + QUIC mesh + MCP server.

Run the local stack with `deploy/docker-compose.yml`:

```bash
docker compose -f deploy/docker-compose.yml up --build
```

Always pass `--shm-size=2g` for headful Chrome containers and set both `VANTA_API_TOKEN` and `VANTA_JWT_SECRET` whenever binding to `0.0.0.0`.

## 3. Multi-VPS QUIC Fleet

1. Run `vanta-ctl` on a central host with mTLS mesh certificates in `~/.vanta/mesh/`.
2. Generate a bootstrap script for any new worker VPS:
   ```bash
   vanta vps add --name worker-1 --zone us-east
   ```
3. Worker nodes can pull the prebuilt `vanta-node` binary directly from `GET /v1/bootstrap/vanta-node` (zero Rust compilation on worker nodes).

## 4. Unikraft Cloud

`images/chrome-headful/Kraftfile` is configured to run `vanta-node --pid1` directly as a Unikraft unikernel for sub-30 ms cold resume without `supervisord`, `neko`, or GStreamer overhead.
