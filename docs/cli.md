# CLI and `~/.vanta` Reference

The `vanta` CLI automatically starts and reuses a local `vanta-node` daemon if no remote `VANTA_CTL_URL` is configured.

## Dot-Directory (`~/.vanta`)

All local state lives under `~/.vanta` (override with `VANTA_HOME`):

```text
~/.vanta/
  local-node.json     # Local daemon bind address, PID, and 0600 API/JWT tokens
  profiles/           # Persistent browser profiles (leased exclusively per session)
  vault.db            # AES-256-GCM encrypted secrets and portable session state
  mesh/               # mTLS client/server certificates for remote VPS nodes
```

On remote worker VPSes, `vanta-node` uses the same layout under `/var/lib/vanta` (systemd) or `$VANTA_HOME`.

## Essential Commands

```bash
# Check local binaries, Chrome, and environment
vanta doctor

# Navigation and AXTree snapshots
vanta open https://example.com
vanta snapshot -i -c
vanta snapshot -i -c --diff

# Interactions
vanta click @e3
vanta fill @e5 "hello"
vanta press Enter
vanta scroll down 500

# Tabs and network
vanta tab list
vanta tab new https://docs.rs
vanta network bandwidth --block-ads true
vanta network to_flow --name checkout-flow

# Multi-VPS fleet (when pointed at vanta-ctl)
vanta vps list
vanta vps add --name eu-1 --zone eu-central --host 203.0.113.10
vanta session create --engine chrome --headful
vanta session takeover <id>
vanta session read-only <id>

# Local daemon management
vanta daemon status
vanta daemon stop
```

## Key Environment Variables

| Variable | Purpose |
| :--- | :--- |
| `VANTA_HOME` | Override `~/.vanta` dot-directory path. |
| `VANTA_API_TOKEN` | Bearer token for `/v1/*` API authentication. |
| `VANTA_JWT_SECRET` | HS256 secret (>= 32 bytes) signing `/s/{id}` live-view links. |
| `VANTA_CHROME_BIN` | Explicit path to Chrome/Chromium binary. |
| `VANTA_CTL_URL` | Remote `vanta-ctl` base URL for fleet CLI commands. |
| `PULSE_SINK` | PulseAudio virtual sink name (`vanta_sink`) for live audio capture. |
