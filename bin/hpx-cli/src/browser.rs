use std::{
    collections::HashSet,
    io::Write,
    path::PathBuf,
    time::{Duration, Instant},
};

use eyre::Context;
use hpx_browser::{page::Page, resource_loader::ResourceType};
use tokio::sync::Semaphore;

use crate::cli::DumpFormat;

pub(crate) struct FetchConfig {
    pub url: String,
    pub dump: DumpFormat,
    pub selector: Option<String>,
    pub wait: u64,
    pub timeout: u64,
    pub wait_until: String,
    pub eval: Option<String>,
    pub output: Option<PathBuf>,
    pub quiet: bool,
    pub allow_private_network: bool,
    pub block_types: HashSet<ResourceType>,
}

pub(crate) struct ScrapeConfig {
    pub urls: Vec<String>,
    pub eval: Option<String>,
    pub concurrency: usize,
    pub format: String,
    pub timeout: u64,
    pub quiet: bool,
    pub allow_private_network: bool,
}

pub(crate) struct ServeConfig {
    pub port: u16,
    pub host: String,
    pub stealth: bool,
    pub workers: u16,
    pub quiet: bool,
    pub allow_private_network: bool,
    pub command_timeout: std::time::Duration,
}

/// Parse `--block` resource names into the browser resource filter.
pub(crate) fn parse_block_types(values: &[String]) -> eyre::Result<HashSet<ResourceType>> {
    let mut types = HashSet::new();
    for value in values {
        let Some(resource_type) = ResourceType::from_name(value) else {
            eyre::bail!(
                "unknown resource type '{value}' (expected one of: stylesheet, script, image, font, media)"
            );
        };
        types.insert(resource_type);
    }
    Ok(types)
}

pub(crate) async fn handle_fetch(config: FetchConfig) -> eyre::Result<()> {
    let FetchConfig {
        url,
        dump,
        selector,
        wait,
        timeout,
        wait_until,
        eval,
        output,
        quiet,
        allow_private_network,
        block_types,
    } = config;

    if !quiet {
        eprintln!("fetch: {url} (dump={dump:?}, wait={wait}s, timeout={timeout}s)");
    }

    // Hard deadline: use tokio::time::timeout so Drop runs normally on timeout.
    // ponytail: HPX_CDP_COMMAND_TIMEOUT_MS and HPX_SCRIPT_DEADLINE_MS
    // not yet wired to browser config. Add when CDP command timeout is implemented.
    let deadline = Duration::from_secs(timeout + wait + 10);

    let outcome = tokio::time::timeout(deadline, async {
        // Original format: short-circuit browser, use raw HTTP client.
    if dump == DumpFormat::Original {
        // SSRF check — reject private/special-use IPs unless explicitly allowed.
        // Uses DNS resolution to prevent DNS rebinding attacks.
        let parsed = url::Url::parse(&url)?;
        if !allow_private_network
            && let Some(host) = parsed.host_str()
            && hpx_browser::net::ssrf::is_forbidden_resolved(host).await
        {
            eyre::bail!(
                "SSRF protection: request to {host} is forbidden (use --allow-private-network to bypass)"
            );
        }

        let client = hpx::Client::new();
        let resp = client.get(&url).send().await.wrap_err("fetch failed")?;
        let bytes = resp.bytes().await.wrap_err("reading response body")?;
        write_output(&output, &bytes)?;
        return Ok(());
    }

    match wait_until.as_str() {
        // `Page::navigate` already runs subresources and scripts and waits for
        // the load event; `domcontentloaded` is earlier in the same path.
        "load" | "domcontentloaded" => {}
        "networkidle" | "networkidle0" | "networkidle2" => eyre::bail!(
            "--wait-until '{wait_until}' is not implemented; use --wait and --selector instead"
        ),
        other => eyre::bail!(
            "unsupported --wait-until value '{other}' (expected load or domcontentloaded)"
        ),
    }

    // Page is !Send, so spawn a dedicated std::thread with its own runtime.
    let url_clone = url.clone();
    let (tx, rx) = tokio::sync::oneshot::channel::<eyre::Result<String>>();

    std::thread::spawn(move || {
        let rt = match tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
        {
            Ok(rt) => rt,
            Err(e) => {
                let _ = tx.send(Err(eyre::Report::from(e)));
                return;
            }
        };

        let result = rt.block_on(async move {
            let mut page = Page::new();
            page.set_allow_private_network(allow_private_network);
            page.set_subresource_block_types(block_types);
            page.navigate(&url_clone)
                .await
                .wrap_err("navigation failed")?;

            if wait > 0 {
                tokio::time::sleep(Duration::from_secs(wait)).await;
                // Timers and promise callbacks scheduled by page scripts only
                // run while the JS event loop is polled; a plain sleep would
                // leave all of that work pending.
                page.pump_javascript().await;
            }

            if let Some(selector) = selector {
                let deadline = Instant::now() + Duration::from_secs(timeout);
                while !page.has_element(&selector) {
                    if Instant::now() >= deadline {
                        return Err(eyre::eyre!(
                            "selector '{selector}' did not appear within {timeout}s"
                        ));
                    }
                    page.pump_javascript().await;
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
            }

            let content = if let Some(expression) = eval {
                page.evaluate(&expression)
                    .wrap_err("evaluating --eval expression")?
            } else {
                match dump {
                    DumpFormat::Html => page.content().to_string(),
                    DumpFormat::Text => page
                        .text_content()
                        .await
                        .wrap_err("text extraction failed")?,
                    DumpFormat::Links => {
                        let html = page.content();
                        let links = extract_links(html);
                        format_links_tsv(&links)
                    }
                    DumpFormat::Assets => {
                        let html = page.content();
                        let assets = extract_assets(html);
                        format_assets_ndjson(&assets)
                    }
                    DumpFormat::Markdown => page.to_markdown(),
                    DumpFormat::Cookies => {
                        let cookies = page.all_cookies().await;
                        serde_json::to_string_pretty(&cookies)?
                    }
                    DumpFormat::Original => {
                        return Err(eyre::eyre!(
                            "internal error: Original format handled above"
                        ));
                    }
                }
            };

            Ok::<_, eyre::Report>(content)
        });

        let _ = tx.send(result);
    });

        // Await a tokio oneshot rather than a blocking `recv()` on the
        // blocking pool: when the timeout fires, a blocking-pool task would
        // keep waiting on the stuck worker thread and runtime shutdown would
        // wait for it forever. Dropping this receiver leaves nothing behind,
        // and the detached worker thread dies with the process.
        let content = rx.await.wrap_err("page worker thread panicked")??;

        write_output(&output, content.as_bytes())?;
        Ok(())
    })
    .await;

    match outcome {
        Ok(result) => result,
        Err(_) => Err(eyre::eyre!("fetch timed out after {}s", deadline.as_secs())),
    }
}

fn write_output(path: &Option<PathBuf>, data: &[u8]) -> eyre::Result<()> {
    if let Some(p) = path {
        std::fs::write(p, data).wrap_err_with(|| format!("writing {}", p.display()))
    } else {
        std::io::stdout()
            .write_all(data)
            .wrap_err("writing to stdout")?;
        Ok(())
    }
}

fn extract_links(html: &str) -> Vec<(String, String)> {
    // Domain logic lives in the library so other frontends reuse it.
    hpx_browser::extract::extract_links(html)
}

fn extract_assets(html: &str) -> Vec<(String, String)> {
    hpx_browser::extract::extract_assets(html)
}

fn format_links_tsv(links: &[(String, String)]) -> String {
    let mut out = String::new();
    for (url, text) in links {
        // Strip newlines from text to keep each entry on one line.
        let clean = text.replace(['\n', '\r'], " ");
        out.push_str(url);
        out.push('\t');
        out.push_str(&clean);
        out.push('\n');
    }
    out
}

fn format_assets_ndjson(assets: &[(String, String)]) -> String {
    let mut out = String::new();
    for (url, asset_type) in assets {
        let line = serde_json::json!({"url": url, "type": asset_type});
        out.push_str(&line.to_string());
        out.push('\n');
    }
    out
}

#[derive(serde::Serialize)]
struct ScrapeResult {
    url: String,
    title: Option<String>,
    html: Option<String>,
    text: Option<String>,
    eval: Option<String>,
    time_ms: u64,
    error: Option<String>,
}

pub(crate) async fn handle_scrape(config: ScrapeConfig) -> eyre::Result<()> {
    let ScrapeConfig {
        urls,
        eval,
        concurrency,
        format,
        timeout,
        quiet,
        allow_private_network,
    } = config;

    if !quiet {
        eprintln!(
            "scrape: {} urls (concurrency={concurrency}, format={format}, timeout={timeout}s)",
            urls.len()
        );
        if let Some(expr) = &eval {
            eprintln!("  eval: {expr}");
        }
        eprintln!("  allow_private_network: {allow_private_network}");
    }

    let sem = std::sync::Arc::new(Semaphore::new(concurrency));
    let eval = std::sync::Arc::new(eval);

    let mut handles = Vec::with_capacity(urls.len());
    for url in urls {
        let permit = sem.clone().acquire_owned().await?;
        let eval = eval.clone();

        handles.push(tokio::spawn(async move {
            let result =
                scrape_single_url(&url, eval.as_deref(), timeout, allow_private_network).await;
            drop(permit);
            result
        }));
    }

    let mut results: Vec<ScrapeResult> = Vec::with_capacity(handles.len());
    for h in handles {
        results.push(h.await.wrap_err("task join")?);
    }

    if format.as_str() == "text" {
        for r in &results {
            if let Some(err) = &r.error {
                eprintln!("error: {} — {err}", r.url);
            } else {
                let snippet = r
                    .text
                    .as_deref()
                    .or(r.html.as_deref())
                    .unwrap_or("")
                    .chars()
                    .take(200)
                    .collect::<String>();
                println!("{}: {}", r.url, snippet);
            }
        }
    } else {
        let json = serde_json::to_string_pretty(&results)?;
        println!("{json}");
    }

    Ok(())
}

/// Scrape a single URL in-process. Page is !Send, so it runs on a dedicated
/// std::thread with its own single-threaded tokio runtime.
async fn scrape_single_url(
    url: &str,
    eval: Option<&str>,
    timeout: u64,
    allow_private_network: bool,
) -> ScrapeResult {
    let t0 = Instant::now();
    let url_owned = url.to_string();
    let eval_owned = eval.map(|e| e.to_string());
    let url_for_err = url_owned.clone();

    let (tx, rx) = tokio::sync::oneshot::channel::<eyre::Result<ScrapeResult>>();

    std::thread::spawn(move || {
        let rt = match tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
        {
            Ok(rt) => rt,
            Err(e) => {
                let _ = tx.send(Err(eyre::Report::from(e)));
                return;
            }
        };

        let result = rt.block_on(async move {
            let mut page = Page::new();
            page.set_allow_private_network(allow_private_network);
            page.navigate(&url_owned)
                .await
                .wrap_err("navigation failed")?;

            let title = page.title().to_string();
            let html = page.content().to_string();
            let text = page
                .text_content()
                .await
                .wrap_err("text extraction failed")
                .ok();

            let (eval_result, eval_error) = if let Some(ref expr) = eval_owned {
                match page.evaluate(expr) {
                    Ok(value) => (Some(value), None),
                    Err(error) => (None, Some(error.to_string())),
                }
            } else {
                (None, None)
            };

            Ok::<_, eyre::Report>(ScrapeResult {
                url: url_owned,
                title: Some(title).filter(|s| !s.is_empty()),
                html: Some(html),
                text,
                eval: eval_result,
                time_ms: t0.elapsed().as_millis() as u64,
                error: eval_error,
            })
        });

        let _ = tx.send(result);
    });

    // Await a tokio oneshot under the per-URL timeout: a blocking `recv()`
    // parked a runtime worker thread and could never time out. On timeout the
    // receiver is dropped and the stuck worker thread is abandoned; it dies
    // with the process.
    let error = match tokio::time::timeout(Duration::from_secs(timeout), rx).await {
        Ok(Ok(Ok(r))) => return r,
        Ok(Ok(Err(e))) => e.to_string(),
        Ok(Err(_)) => "worker thread panicked".to_string(),
        Err(_) => format!("timed out after {timeout}s"),
    };
    ScrapeResult {
        url: url_for_err,
        title: None,
        html: None,
        text: None,
        eval: None,
        time_ms: t0.elapsed().as_millis() as u64,
        error: Some(error),
    }
}

pub(crate) async fn handle_serve(config: ServeConfig) -> eyre::Result<()> {
    let ServeConfig {
        port,
        host,
        stealth,
        workers,
        quiet,
        allow_private_network,
        command_timeout,
    } = config;

    let html = "<html><body></body></html>";
    let bind_host: std::net::IpAddr = host
        .parse()
        .wrap_err_with(|| format!("invalid --host address: {host}"))?;

    if !bind_host.is_loopback() {
        eprintln!(
            "WARNING: CDP WebSocket bound to {host}:{port} — accessible to external networks. Full browser control is exposed."
        );
    }

    if workers == 0 {
        eyre::bail!("--workers must be at least 1");
    }

    // Overflow check: port + workers must not exceed u16 range.
    let max_port = u32::from(port) + u32::from(workers) - 1;
    if max_port > u32::from(u16::MAX) {
        eyre::bail!("port {port} + workers {workers} exceeds u16 range (max 65535)");
    }

    let options = hpx_browser::protocol::ServerOptions {
        allow_private_network,
        command_timeout,
        ..Default::default()
    };
    let limits = hpx_browser::protocol::ServerLimits {
        bind_host,
        ..Default::default()
    };

    if workers == 1 {
        let server = hpx_browser::protocol::server::CdpServer::start_with_options_and_limits(
            html, port, stealth, None, options, limits,
        )
        .map_err(|e| eyre::eyre!("failed to start CDP server: {}", e))?;

        if !quiet {
            println!("hpx serve v{}", env!("CARGO_PKG_VERSION"));
            println!("CDP WebSocket URL: {}", server.ws_url());
        }

        tokio::signal::ctrl_c().await?;
        drop(server);
    } else {
        // Each worker listens on its own port. A round-robin parent proxy is
        // provided by the dedicated `hpxless --workers N` binary; `hpx serve`
        // keeps the in-process workers separate so CDP clients can pick one.
        let mut servers = Vec::with_capacity(workers as usize);
        for i in 0..workers {
            let p = port + i;
            let server = hpx_browser::protocol::server::CdpServer::start_with_options_and_limits(
                html,
                p,
                stealth,
                None,
                options.clone(),
                limits.clone(),
            )
            .map_err(|e| eyre::eyre!("failed to start CDP server on port {}: {}", p, e))?;
            if !quiet {
                println!(
                    "hpx serve v{} — worker {} CDP WebSocket URL: {}",
                    env!("CARGO_PKG_VERSION"),
                    i,
                    server.ws_url()
                );
            }
            servers.push(server);
        }

        tokio::signal::ctrl_c().await?;
        drop(servers);
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extract_links_basic() {
        let html = r#"<html><body>
<a href="https://example.com">Example</a>
<a href="/relative">Relative</a>
<a>No Href</a>
</body></html>"#;
        let links = extract_links(html);
        assert_eq!(links.len(), 2);
        assert_eq!(links[0].0, "https://example.com");
        assert_eq!(links[0].1, "Example");
        assert_eq!(links[1].0, "/relative");
        assert_eq!(links[1].1, "Relative");
    }

    #[test]
    fn extract_links_empty() {
        let html = "<html><body><p>No links</p></body></html>";
        let links = extract_links(html);
        assert!(links.is_empty());
    }

    #[test]
    fn extract_assets_basic() {
        let html = r#"<html><head>
<script src="/app.js"></script>
<link href="/style.css" rel="stylesheet">
</head><body>
<img src="/logo.png">
</body></html>"#;
        let assets = extract_assets(html);
        assert_eq!(assets.len(), 3);
        assert_eq!(assets[0], ("/app.js".to_string(), "script".to_string()));
        assert_eq!(assets[1], ("/style.css".to_string(), "link".to_string()));
        assert_eq!(assets[2], ("/logo.png".to_string(), "img".to_string()));
    }

    #[test]
    fn extract_assets_empty() {
        let html = "<html><body><p>No assets</p></body></html>";
        let assets = extract_assets(html);
        assert!(assets.is_empty());
    }

    #[test]
    fn format_links_tsv_basic() {
        let links = vec![
            ("https://a.com".to_string(), "A".to_string()),
            ("https://b.com".to_string(), "B\nNewline".to_string()),
        ];
        let tsv = format_links_tsv(&links);
        assert_eq!(tsv, "https://a.com\tA\nhttps://b.com\tB Newline\n");
    }

    #[test]
    fn format_assets_ndjson_basic() {
        let assets = vec![
            ("/a.js".to_string(), "script".to_string()),
            ("/b.css".to_string(), "link".to_string()),
        ];
        let ndjson = format_assets_ndjson(&assets);
        let lines: Vec<serde_json::Value> = ndjson
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0]["url"], "/a.js");
        assert_eq!(lines[0]["type"], "script");
        assert_eq!(lines[1]["url"], "/b.css");
        assert_eq!(lines[1]["type"], "link");
    }

    #[test]
    fn scrape_result_serializes() {
        let r = ScrapeResult {
            url: "https://example.com".to_string(),
            title: Some("Example".to_string()),
            html: Some("<html></html>".to_string()),
            text: None,
            eval: None,
            time_ms: 42,
            error: None,
        };
        let json = serde_json::to_string(&r).expect("serialize");
        assert!(json.contains("https://example.com"));
        assert!(json.contains("Example"));
    }

    #[test]
    fn scrape_result_error_serializes() {
        let r = ScrapeResult {
            url: "https://bad.example".to_string(),
            title: None,
            html: None,
            text: None,
            eval: None,
            time_ms: 100,
            error: Some("timeout".to_string()),
        };
        let json = serde_json::to_string(&r).expect("serialize");
        assert!(json.contains("timeout"));
    }

    #[test]
    fn extract_links_nested_elements() {
        let html = r#"<html><body>
<a href="https://example.com"><span>Nested</span> Text</a>
</body></html>"#;
        let links = extract_links(html);
        assert_eq!(links.len(), 1);
        assert_eq!(links[0].0, "https://example.com");
        assert!(links[0].1.contains("Nested"));
        assert!(links[0].1.contains("Text"));
    }

    #[test]
    fn cdp_server_starts_and_stops() {
        let server =
            hpx_browser::protocol::server::CdpServer::start_ephemeral("<html><body></body></html>")
                .expect("CdpServer should start");
        assert!(server.port() > 0);
        assert!(server.ws_url().contains("127.0.0.1"));
        drop(server);
    }

    #[test]
    fn extract_assets_multiple_scripts() {
        let html = r#"<html><head>
<script src="/a.js"></script>
<script src="/b.js"></script>
<script>inline</script>
</head></html>"#;
        let assets = extract_assets(html);
        assert_eq!(assets.len(), 2);
        assert_eq!(assets[0].0, "/a.js");
        assert_eq!(assets[1].0, "/b.js");
    }

    #[test]
    fn ndjson_escapes_special_characters() {
        let assets = vec![
            (
                "https://example.com/path?q=\"hello\"".to_string(),
                "script".to_string(),
            ),
            (
                "https://example.com/normal".to_string(),
                "style".to_string(),
            ),
        ];
        let output = super::format_assets_ndjson(&assets);
        for line in output.lines() {
            let parsed: serde_json::Value =
                serde_json::from_str(line).expect("each NDJSON line must be valid JSON");
            assert!(parsed["url"].is_string());
            assert!(parsed["type"].is_string());
        }
        // Verify the URL with quotes is properly escaped
        let first_line = output.lines().next().unwrap();
        assert!(
            first_line.contains("\\\"hello\\\""),
            "quotes should be escaped"
        );
    }
}
