# Tier 2: Live 60 FPS Human Handoff and Multi-VPS Fleet

Use Tier 2 when a human needs to observe an agent in real time, take over for login/2FA/CAPTCHA, or switch across remote VPS nodes and profiles.

## 1. Live View URLs

- Bare canvas (chromeless, ideal for iframes): `/s/{id}?t=<jwt>`
- With slim bottom status dock (node/profile switcher, takeover pill, audio toggle, FPS, RTT, CPU, RAM): `/s/{id}?ui=1&t=<jwt>`
- Server-enforced read-only: `/s/{id}?ro=1&t=<jwt>`

Live views stream 60 FPS `libx264` (`HBV1`) and 48 kHz stereo Opus audio (`HBA1`) over HTTPS WebCodecs (0 ms startup) and upgrade automatically to `str0m` WebRTC UDP when UDP ports are open.

## 2. Atomic Human Takeover Protocol

- Any human click, scroll, or keypress (or `POST /v1/control/takeover`) switches the session to `HumanControl`.
- Agent page actions immediately return `{"ok":false,"error":{"code":"human_takeover_active"}}`.
- Wait until the human clicks `HumanControl` in the `?ui=1` dock or calls `POST /v1/control/release` before resuming agent actions.

## 3. Multi-VPS Fleet and `~/.vanta`

- Local daemon state, profiles, vault DB, and mesh certificates live in `~/.vanta` (or `$VANTA_HOME`).
- Add a remote VPS node to `vanta-ctl`:
  ```bash
  vanta vps add --name worker-1 --zone us-east --host 203.0.113.10
  ```
- Worker nodes can fetch the prebuilt `vanta-node` binary from `GET /v1/bootstrap/vanta-node` with zero compilation on the remote host.
