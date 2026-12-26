# Tier 0: Fetch, Map, Scrape, Crawl, and Flow Replay

Use Tier 0 first whenever a page can be fetched over HTTP without interactive browser state. All Tier 0 endpoints enforce `EgressPolicy` (SSRF and DNS rebinding protection).

## 1. Discover URLs (`/v1/map`)

Parses `robots.txt`, nested `sitemap.xml` indexes, and streaming `<a href>` links:

```bash
curl -fsS -X POST http://127.0.0.1:10001/v1/map \
  -H "Authorization: Bearer $VANTA_API_TOKEN" \
  -H "Content-Type: application/json" \
  -d '{"url":"https://docs.rs","max_urls":100}'
```

## 2. Scrape to Clean Markdown or PDF Text (`/v1/scrape`)

Extracts Mozilla Readability content, LLM-ready Markdown, metadata, links, or PDF text. If `auto_escalate` is `true` (default) and the page is a JS-only shell or bot-blocked (`needs_browser: true`), `vanta-node` renders it in a warm Chrome tab automatically.

```bash
curl -fsS -X POST http://127.0.0.1:10001/v1/scrape \
  -H "Authorization: Bearer $VANTA_API_TOKEN" \
  -H "Content-Type: application/json" \
  -d '{"url":"https://news.ycombinator.com","auto_escalate":true}'
```

## 3. Bounded Concurrent Crawl (`/v1/crawl`)

```bash
curl -fsS -X POST http://127.0.0.1:10001/v1/crawl \
  -H "Authorization: Bearer $VANTA_API_TOKEN" \
  -H "Content-Type: application/json" \
  -d '{"url":"https://example.com","max_pages":20,"max_depth":2,"same_origin":true}'
```

## 4. Record and Replay Deterministic HTTP Flows

Convert captured browser traffic into a redacted, parameterized Tier 0 flow:

```bash
curl -fsS -X POST http://127.0.0.1:10001/v1/exec \
  -H "Authorization: Bearer $VANTA_API_TOKEN" \
  -H "Content-Type: application/json" \
  -d '{"session_id":"live","command":"network","args_json":"{\"action\":\"to_flow\",\"name\":\"my-flow\"}","timeout_ms":10000}'
```
