# Tier 1: Interactive Browser Control, AXTree, and Batching

Use Tier 1 when pages require JavaScript execution, authentication, form submission, or multi-tab navigation.

## 1. Compact Multi-Frame AXTree Loop

`snapshot -i -c` returns interactive elements across the main frame and child iframes with stable `@eN` refs:

```bash
vanta open https://example.com
vanta snapshot -i -c
vanta click @e3
vanta fill @e5 "query"
vanta press Enter
```

Use `--diff` on follow-up snapshots to read only what changed since the previous step.

## 2. High-Level Primitives (`/v1/observe`, `/v1/act`, `/v1/extract`)

- **Observe:** List actionable elements matching a phrase:
  ```json
  POST /v1/observe  {"session_id":"live","instruction":"login"}
  ```
- **Act:** Deterministically resolve and execute an action against the live AXTree:
  ```json
  POST /v1/act      {"session_id":"live","instruction":"click Sign in"}
  ```
- **Extract:** Pull Readability Markdown, metadata, and links from the active tab:
  ```json
  POST /v1/extract  {"session_id":"live","include_links":true}
  ```

## 3. Stealth, Ad-Blocking, and Bandwidth Control

Launch sessions with `--stealth` to inject `Page.addScriptToEvaluateOnNewDocument` fingerprint and Web Worker patches plus `Sec-CH-UA` scrubbing. Cut page load time by blocking ads and heavy media:

```json
POST /v1/exec
{
  "session_id": "live",
  "command": "network",
  "args_json": "{\"action\":\"bandwidth\",\"block_ads\":true,\"block_images\":true,\"block_media\":true}",
  "timeout_ms": 5000
}
```

## 4. In-Node Lua 5.4 Batching (`/v1/script`)

When repeating clicks, scrolls, or extractions in a loop, send a single Lua script to `/v1/script` (or JSON plan to `/v1/batch`) so steps run inside `vanta-node` without per-step network round trips.
