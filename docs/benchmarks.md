# Vanta Benchmarks (v0.1.0)

Raw dataset: [benchmarks/vanta-benchmarks.csv](../benchmarks/vanta-benchmarks.csv) (63 measurements across 19 tests).

## Headline Results

| Metric | Vanta | Comparison | Notes |
| :--- | ---: | :--- | :--- |
| Stream bandwidth (60 FPS, 720p) | 4.62 Mbps | 53.80 Mbps (CDP), 56.22 Mbps (agent-browser) | Full window + Opus audio vs JPEG viewport polling |
| Frame rate at 50 ms RTT | 60 FPS | 45 FPS (CDP @ 50 ms), 23 FPS (CDP @ 120 ms) | Local WebRTC/WebCodecs H.264 stream |
| Time to first frame | 13.3 ms | 29.59 ms (CDP) | Local capture to first decoded frame |
| Human takeover lock | 0.60 ms | 0 / 5 leaked agent commands | Server-side atomic fence |
| Tab switch | 24.45 ms | 94.17 ms (agent-browser) | Existing headful session |
| Interactive snapshot (2,000 rows) | 125.9 KB | 450.4 KB (Playwright), 540.6 KB (agent-browser) | Compact `@eN` accessibility refs |
| Idle memory (before Chrome) | 24.9 MiB | 44.3 MiB (browser-use), 110 MiB (Stagehand), 149.1 MiB (Playwright), 312.9 MiB (Steel) | Runtime process RSS |
| Cold startup | 221 ms | 432.5 ms (Stagehand), 1,073.2 ms (Steel) | Process ready |
| 15 KB article scrape | 2.23 ms | 30.02 ms (Playwright), 36.18 ms (agent-browser) | HTTP Readability in Vanta vs browser |
| 143 KB article scrape | 7.49 ms | 46.16 ms (Playwright), 69.55 ms (agent-browser) | HTTP Readability in Vanta vs browser |

## Rust Core Microbenchmarks

| Operation | Median |
| :--- | ---: |
| CDP encode click | 42.6 ns |
| CDP decode click | 339.7 ns |
| CDP route by request | 1,046 ns |
| CDP route by arrival | 1,060 ns |
| AXTree format 50 rows | 4.676 µs |
| AXTree format 250 rows | 23.23 µs |
| AXTree diff 100 rows | 55.41 µs |

## Reproducing Rust Microbenchmarks

```bash
cargo bench -p vanta-axtree -p vanta-cdp-wire -p vanta-cdp-io
```
