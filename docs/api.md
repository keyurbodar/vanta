# HTTP and WebSocket API

All `/v1/*` endpoints require `Authorization: Bearer $VANTA_API_TOKEN` when bound to a non-loopback address. Live-view `/s/{id}` routes require a signed HS256 JWT (`?t=...`) derived from `VANTA_JWT_SECRET`.

## Node API (`vanta-node`)

### Browser Execution
| Method | Route | Purpose |
| :--- | :--- | :--- |
| `POST` | `/v1/exec` | Execute canonical commands (`open`, `snapshot`, `click`, `fill`, `scroll`, `eval`, `tab`, `network`, `screenshot`, `pdf`). |
| `POST` | `/v1/script` | Run sandboxed Lua 5.4 scripts inside the node. |
| `POST` | `/v1/batch` | Run deterministic multi-step JSON plans with output substitution. |
| `POST` | `/v1/observe` | Return actionable `@eN` elements from the multi-frame AXTree. |
| `POST` | `/v1/act` | Resolve and execute a natural-language action (`click`, `fill`). |
| `POST` | `/v1/extract` | Extract Readability Markdown, metadata, and links from the active session. |

### Stateless Fetch, Map, Scrape, and Crawl
| Method | Route | Purpose |
| :--- | :--- | :--- |
| `POST` | `/v1/map` | Discover site URLs from `robots.txt`, `sitemap.xml`, and page links. |
| `POST` | `/v1/scrape` | Fast SSRF-checked scrape to Markdown/PDF; auto-escalates to Chrome when `needs_browser: true`. |
| `POST` | `/v1/crawl` | Bounded concurrent BFS crawl returning Markdown per visited page. |
| `POST` | `/v1/pdf` | Render any URL to PDF via headless/headful Chrome. |
| `POST` | `/v1/screenshot` | Capture PNG/JPEG screenshot of any URL. |

### Control, Network, Files, and Processes
| Method | Route | Purpose |
| :--- | :--- | :--- |
| `GET` / `POST` | `/v1/control`, `/v1/control/{takeover,release,lock-readonly}` | Inspect or change session control mode. |
| `GET` / `PUT` | `/v1/network/egress-policy` | Tighten or inspect SSRF egress filtering. |
| `GET` / `POST` / `DELETE` | `/v1/fs/{list,read,write,mkdir,delete,move,zip,unzip}` | Symlink-safe jailed filesystem API. |
| `GET` / `POST` | `/v1/process/{exec,spawn,{id},{id}/kill,{id}/output}` | Process-group reaped command execution. |
| `GET` | `/healthz`, `/metrics` | Health status and Prometheus metrics. |

## Live View Routes (`/s/{id}`)

- `GET /s/{id}?t=<jwt>`: Bare-canvas live view.
- `GET /s/{id}?ui=1&t=<jwt>`: Live view with the slim bottom status dock (node/profile switcher, takeover toggle, audio toggle, FPS, RTT, CPU, RAM).
- `GET /s/{id}?ro=1&t=<jwt>`: Server-enforced read-only live view.
- `WS /s/{id}/rtc`: `str0m` WebRTC signaling.
- `WS /s/{id}/stream`: Binary `HBV1` H.264 video + `HBA1` Opus audio + JSON input, clipboard, file upload, and telemetry.

## Control Plane API (`vanta-ctl`)

- `GET/POST /v1/sessions`, `GET/DELETE /v1/sessions/{id}`, `POST /v1/sessions/{id}/{exec,escalate}`
- `GET /v1/nodes`, `POST /v1/nodes/{register,bootstrap-script}`, `GET /v1/bootstrap/vanta-node`
- `GET /v1/profiles`, `PUT/DELETE /v1/profiles/{name}`, `POST /v1/profiles/{name}/lease`
- `GET/POST /v1/flows`, `GET/DELETE /v1/flows/{name}`
- `POST /mcp`: Streamable HTTP MCP server (62 tools).
