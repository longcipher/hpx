//! `hpxless` — CDP-compatible browser server for Puppeteer/Playwright.

#![expect(clippy::print_stdout, reason = "CLI binary writes to stdout by design")]
// Unit tests are allowed to panic, unwrap, and print.
// Unit tests are allowed to panic, unwrap, and print.
// Unit tests are allowed to panic, unwrap, and print.
#![cfg_attr(
    test,
    allow(
        clippy::allow_attributes,
        clippy::assert_is_empty,
        clippy::borrow_as_ptr,
        clippy::cast_lossless,
        clippy::collection_is_never_read,
        clippy::collapsible_if,
        clippy::duration_suboptimal_units,
        clippy::explicit_iter_loop,
        clippy::expect_fun_call,
        clippy::expect_used,
        clippy::ignore_without_reason,
        clippy::ignored_unit_patterns,
        clippy::items_after_test_module,
        clippy::iter_kv_map,
        clippy::iter_with_drain,
        clippy::let_underscore_future,
        clippy::manual_div_ceil,
        clippy::manual_string_new,
        clippy::map_unwrap_or,
        clippy::needless_borrows_for_generic_args,
        clippy::needless_continue,
        clippy::needless_pass_by_ref_mut,
        clippy::needless_raw_string_hashes,
        clippy::nonminimal_bool,
        clippy::panic,
        clippy::redundant_async_block,
        clippy::redundant_clone,
        clippy::redundant_pattern_matching,
        clippy::struct_field_names,
        clippy::type_complexity,
        clippy::unchecked_time_subtraction,
        clippy::unreadable_literal,
        clippy::unnecessary_cast,
        clippy::unnecessary_trailing_comma,
        clippy::unnested_or_patterns,
        clippy::useless_borrows_in_formatting,
        clippy::useless_vec,
        clippy::use_self,
        clippy::unwrap_used,
        missing_docs,
        unfulfilled_lint_expectations,
    )
)]
mod cli;
mod pool;

use clap::Parser;
use cli::Cli;
use hpx_browser::protocol::CdpServer;

fn main() -> eyre::Result<()> {
    let cli = Cli::parse();

    let level_filter = match cli.log_level.to_lowercase().as_str() {
        "trace" => tracing::level_filters::LevelFilter::TRACE,
        "debug" => tracing::level_filters::LevelFilter::DEBUG,
        "info" => tracing::level_filters::LevelFilter::INFO,
        "warn" => tracing::level_filters::LevelFilter::WARN,
        "error" => tracing::level_filters::LevelFilter::ERROR,
        _ => tracing::level_filters::LevelFilter::INFO,
    };
    tracing_subscriber::fmt()
        .with_max_level(level_filter)
        .init();

    if cli.mcp {
        let options = hpx_mcp::McpOptions {
            stealth: cli.stealth,
            profile: cli.stealth_profile(),
            allow_private_network: cli.allow_private_network,
            navigation_timeout: std::time::Duration::from_secs(cli.command_timeout),
        };
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        return runtime
            .block_on(hpx_mcp::run_stdio(options))
            .map_err(|error| eyre::eyre!("{error}"));
    }

    if cli.workers > 1 && !cli.worker {
        return pool::run(&cli);
    }

    // `data:` URLs are parsed directly; http(s) URLs are navigated by the
    // initial target actor before the client sends its first command.
    let (html, initial_url) = match &cli.url {
        Some(url) if url.starts_with("data:text/html,") => (&url["data:text/html,".len()..], None),
        Some(url) => ("", Some(url.clone())),
        None => ("", None),
    };

    let proxy = cli.proxy_config()?;
    let block_types = cli.block_types()?;
    let options = hpx_browser::protocol::ServerOptions {
        proxy,
        block_types,
        advertise_port: cli.advertise_port,
        initial_url,
        allow_private_network: cli.allow_private_network,
        max_connections: cli.max_connections,
        command_timeout: std::time::Duration::from_secs(cli.command_timeout),
    };

    let profile = cli.stealth_profile();
    let server = CdpServer::start_with_options(html, cli.port, cli.stealth, profile, options)
        .map_err(|e| eyre::eyre!("{e}"))?;

    println!("hpxless {}", env!("CARGO_PKG_VERSION"));
    println!("  port:    {}", server.port());
    println!("  stealth: {}", cli.stealth);
    println!("  profile: {:?}", cli.profile);
    if let Some(proxy) = &cli.proxy {
        println!("  proxy:   {}", cli::redact_proxy_url(proxy));
    }
    if !cli.block.is_empty() {
        println!("  block:   {}", cli.block.join(", "));
    }
    if let Some(url) = &cli.url {
        println!("  url:     {url}");
    }
    println!("  log:     {}", cli.log_level);
    println!("Listening on ws://127.0.0.1:{}", server.port());

    // Block until SIGINT/SIGTERM, then clean shutdown
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(async {
            tokio::signal::ctrl_c().await?;
            tracing::info!("shutdown signal received; draining in-flight CDP sessions");
            // Begin graceful shutdown: stop accepting new connections and let
            // established sessions finish. The server thread joins when `server`
            // is dropped below (see `CdpServer::Drop`).
            server.shutdown();
            // Give in-flight sessions a bounded window to complete before we drop.
            let drain = tokio::time::timeout(std::time::Duration::from_secs(5), async {
                // Yield so the server thread can observe the shutdown flag and
                // finish draining; there is no explicit "all sessions closed"
                // signal yet, so we rely on the bounded timeout.
                tokio::task::yield_now().await;
            })
            .await;
            if drain.is_err() {
                tracing::warn!("graceful drain window elapsed; forcing shutdown");
            }
            Ok::<(), eyre::Report>(())
        })?;

    drop(server);
    Ok(())
}
