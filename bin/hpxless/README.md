# hpxless

Standalone CDP-compatible headless browser server built on [hpx-browser](../../crates/hpx-browser).

Start hpxless, point Puppeteer or Playwright at it — no Chrome required.

## Usage

```bash
# Start on default port 9222
hpxless

# Custom port with stealth enabled
hpxless --port 9222 --stealth

# Navigate to an http(s) or data: URL on connect
hpxless --url https://example.com

# Block resource types (not URL patterns)
hpxless --block images,media

# Use a proxy
hpxless --proxy socks5://127.0.0.1:1080

# Local dev server / test fixture
hpxless --url http://127.0.0.1:3000 --allow-private-network

# Stdio MCP server instead of CDP
hpxless --mcp
```

## CLI Flags

| Flag | Default | Description |
|------|---------|-------------|
| `--port` | `9222` | WebSocket port for CDP server |
| `--stealth` | `false` | Enable anti-detection mode |
| `--profile` | `chrome` | Browser profile: `chrome`, `firefox`, `safari` |
| `--proxy` | — | Proxy URL (HTTP/HTTPS/SOCKS5) |
| `--block` | — | Comma-separated resource types: `stylesheet`, `script`, `image`, `font`, `media` |
| `--url` | — | Navigate the first target to this URL on connect (http(s) or `data:text/html,...`) |
| `--allow-private-network` | `false` | Permit loopback/RFC1918 navigations (local dev servers and tests) |
| `--workers` | `1` | Worker processes behind a TCP load balancer (process isolation) |
| `--mcp` | `false` | Run the stdio MCP server (hpx-mcp tool surface) |
| `--max-connections` | `64` | Maximum simultaneous CDP WebSocket connections per worker |
| `--worker-max-connections` | — | Recycle a worker after N cumulative CDP connections |
| `--worker-max-rss` | — | Recycle a worker above this resident memory (MB) |
| `--worker-max-age` | — | Recycle a worker after this many seconds |
| `--worker-drain-timeout` | `120` | Seconds a replaced worker may keep serving live connections |
| `--command-timeout` | `30` | Per-CDP-command timeout in seconds |
| `--log-level` | `info` | Log level: `trace`, `debug`, `info`, `warn`, `error` |

Environment variables: `HPXLESS_PORT`, `HPXLESS_PROXY`, `HPXLESS_LOG_LEVEL`,
`HPXLESS_ALLOW_PRIVATE_NETWORK`, `HPXLESS_WORKERS`,
`HPXLESS_MAX_CONNECTIONS`, `HPXLESS_COMMAND_TIMEOUT_SECS`,
`HPXLESS_WORKER_MAX_CONNECTIONS`, `HPXLESS_WORKER_MAX_RSS`,
`HPXLESS_WORKER_MAX_AGE`, `HPXLESS_WORKER_DRAIN_TIMEOUT`.

## CDP coverage

The server implements the browser/target lifecycle (`Target.createTarget`,
`attachToTarget`, `setAutoAttach`, flat sessions), navigation with real
`Network` events, `Fetch.enable/continueRequest/fulfillRequest/failRequest`
for main-document interception, `Runtime.evaluate`/`callFunctionOn` with
structured `value`/`unserializableValue`, DOM queries and box models, cookies,
input dispatch, `Emulation.setDeviceMetricsOverride`, screenshots/PDF,
`Accessibility.getFullAXTree`, and history.

It also exposes an agent-oriented `HPX` domain:

| Method | Result |
|---|---|
| `HPX.getMarkdown` | Page Markdown |
| `HPX.getPageInfo` | URL, title, status, MIME |
| `HPX.getStructuredPage` | Headings and links |
| `HPX.getVisibleText` | Visibility-filtered text (`off`/`moderate`/`strict`) |
| `HPX.getArticle` | Readability article (title, byline, excerpt, Markdown) |

## Puppeteer

```js
const puppeteer = require('puppeteer-core');

(async () => {
  const browser = await puppeteer.connect({
    browserWSEndpoint: 'ws://127.0.0.1:9222/devtools/browser',
  });
  const page = await browser.newPage();
  await page.goto('https://example.com');
  console.log(await page.title());
  await browser.disconnect();
})();
```

## Playwright

```python
from playwright.sync_api import sync_playwright

with sync_playwright() as p:
    browser = p.chromium.connect_over_cdp('http://127.0.0.1:9222')
    context = browser.contexts[0]
    page = context.pages[0]
    page.goto('https://example.com')
    print(page.title())
    browser.close()
```

## Architecture

```text
hpxless
├── cli.rs             — clap CLI definition
├── main.rs            — entry point, tracing, CDP server startup
└── tests/             — CDP integration tests

hpx-browser (library)
├── page.rs            — Page navigation, resource loading, history
├── resource_loader.rs — Sub-resource discovery & concurrent fetch
├── js_runtime/        — V8 (deno_core) JavaScript runtime
├── protocol/          — CDP WebSocket server, target actors, domains
├── dom.rs             — DOM abstraction (blitz-dom + Stylo selectors)
├── render.rs          — Pure-Rust CPU paint → PNG/JPEG/PDF
├── article.rs         — Readability article extraction
├── visibility.rs      — Hidden/boilerplate content filtering
├── crawl.rs           — BFS crawler and sitemap discovery
└── stealth.rs         — Anti-detection profiles
```

## License

Apache-2.0
