---
name: vanta
description: Drive web pages, scrape and crawl sites, and coordinate live 60 FPS human-in-the-loop sessions with Vanta.
---

# Vanta Skill

Choose the cheapest tier that solves the task. Load only the reference file for the tier you need.

## Tier Decision Tree

1. **Need URLs, docs, articles, sitemaps, or PDFs with no login or complex JS?**
   Use **Tier 0** (`/v1/map`, `/v1/scrape`, `/v1/crawl`, or recorded HTTP flows). Zero Chrome RAM.
   Read [skills/vanta/references/tier0-crawl.md](skills/vanta/references/tier0-crawl.md).
2. **Need interactive state, JS rendering, forms, tabs, stealth, or multi-step workflows?**
   Use **Tier 1** (`vanta` CLI, `/v1/exec`, `/v1/observe`, `/v1/act`, `/v1/extract`, or Lua `/v1/script`).
   Read [skills/vanta/references/tier1-browser.md](skills/vanta/references/tier1-browser.md).
3. **Need a human to watch, log in, solve 2FA/CAPTCHA, or manage a multi-VPS fleet?**
   Use **Tier 2** (`/s/{id}?ui=1`, atomic `ControlGate` takeover/release, `vanta-ctl`, `~/.vanta`).
   Read [skills/vanta/references/tier2-live-handoff.md](skills/vanta/references/tier2-live-handoff.md).

## Non-Negotiable Rules

1. **Never poll screenshots in a loop.** Use compact AXTree snapshots (`snapshot -i -c`) with `@eN` refs. Take a screenshot only when visual inspection is explicitly required.
2. **Respect `human_takeover_active`.** If a command returns `human_takeover_active`, pause page mutations immediately and wait until control is released.
3. **Never bypass CAPTCHAs or read-only locks.** Hand the signed `/s/{id}` live-view link to a human operator instead.
4. **Never leak tokens or secrets.** Pass `VANTA_API_TOKEN` via `Authorization: Bearer` headers and store persistent credentials in `~/.vanta/vault.db`.

## Deep Reference (Tier 3)

- [docs/architecture.md](docs/architecture.md)
- [docs/api.md](docs/api.md)
- [docs/cli.md](docs/cli.md)
- [docs/deployment.md](docs/deployment.md)
