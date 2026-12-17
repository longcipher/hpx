//! `hpx` — CLI for high-performance HTTP client and download engine.

#![expect(clippy::print_stdout, reason = "CLI binary writes to stdout by design")]
#![expect(clippy::print_stderr, reason = "CLI binary writes to stderr by design")]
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
mod browser;
mod cli;
mod http;
mod output;
mod progress;
mod proxy_test;
mod ws;

use std::time::Duration;

use clap::{CommandFactory, Parser};
use cli::Cli;

fn build_runtime() -> eyre::Result<tokio::runtime::Runtime> {
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(Into::into)
}

#[cfg_attr(feature = "hotpath", hotpath::main)]
fn main() -> eyre::Result<()> {
    #[cfg(feature = "hotpath")]
    {
        // Keep the fmt layer's `RUST_LOG` behaviour identical to
        // `fmt::init()`, and give the SQL layer its own per-layer filter so
        // queries are captured even when `RUST_LOG` is unset. sqlx logs
        // statements at DEBUG by default (`LogSettings::default`).
        use tracing_subscriber::filter::{EnvFilter, LevelFilter};
        use tracing_subscriber::prelude::*;
        tracing_subscriber::registry()
            .with(tracing_subscriber::fmt::layer().with_filter(EnvFilter::from_default_env()))
            .with(hotpath::sqlx_tracing_layer().with_filter(LevelFilter::DEBUG))
            .init();
    }
    #[cfg(not(feature = "hotpath"))]
    tracing_subscriber::fmt::init();

    let mut cli = Cli::parse();

    // Apply timezone from env/flag
    if let Some(tz) = &cli.timezone {
        // SAFETY: called early in main, before any threads read TZ
        unsafe { std::env::set_var("TZ", tz) };
    }

    // Reject globally-declared flags that are parsed but not yet wired into
    // any code path, so users are not silently misled by --help. These flags
    // are hidden from `--help` for the same reason.
    if cli.obey_robots {
        eyre::bail!("--obey-robots is not yet implemented");
    }
    if cli.v8_flags.is_some() {
        eyre::bail!("--v8-flags is not yet implemented");
    }
    if cli.storage_dir.is_some() {
        eyre::bail!("--storage-dir is not yet implemented");
    }

    if cli.help {
        let mut cmd = Cli::command();
        cmd.print_help()?;
        return Ok(());
    }

    // Determine if this is a WebSocket URL before the match (avoids borrow conflict)
    let is_ws = cli.is_websocket_url();

    // Create a single runtime for all subcommands
    let runtime = build_runtime()?;

    // Take ownership of the subcommand, leaving `None` behind so the rest of
    // `cli` remains usable afterwards (avoids partial-move borrow conflicts).
    let command = cli.command.take();

    // Handle dl subcommand
    if let Some(cli::Commands::Dl(dl_cmd)) = command {
        return runtime.block_on(handle_dl_command(
            dl_cmd,
            cli.retry,
            cli.storage_path,
            cli.max_concurrent,
        ));
    }

    // Handle browser subcommands. Each arm returns directly: subcommands
    // never fall through to the bare-URL request path below.
    match command {
        Some(cli::Commands::Fetch {
            url,
            dump,
            selector,
            wait,
            timeout,
            wait_until,
            eval,
            output,
            quiet,
            block,
        }) => {
            let block_types = browser::parse_block_types(&block)?;
            let config = browser::FetchConfig {
                url,
                dump,
                selector,
                wait,
                timeout,
                wait_until,
                eval,
                output,
                quiet,
                allow_private_network: cli.allow_private_network,
                block_types,
            };
            return runtime.block_on(browser::handle_fetch(config));
        }
        Some(cli::Commands::Scrape {
            urls,
            eval,
            concurrency,
            format,
            timeout,
            quiet,
        }) => {
            let config = browser::ScrapeConfig {
                urls,
                eval,
                concurrency,
                format,
                timeout,
                quiet,
                allow_private_network: cli.allow_private_network,
            };
            return runtime.block_on(browser::handle_scrape(config));
        }
        Some(cli::Commands::Serve {
            port,
            host,
            stealth,
            workers,
            allow_file_access,
            storage_dir,
            command_timeout,
            quiet,
        }) => {
            if allow_file_access {
                eyre::bail!("--allow-file-access is not yet implemented");
            }
            if storage_dir.is_some() {
                eyre::bail!("--storage-dir (serve) is not yet implemented");
            }
            let config = browser::ServeConfig {
                port,
                host,
                stealth,
                workers,
                quiet,
                allow_private_network: cli.allow_private_network,
                command_timeout: std::time::Duration::from_secs(command_timeout),
            };
            return runtime.block_on(browser::handle_serve(config));
        }
        Some(cli::Commands::Dl(_)) => {
            // Dl is handled by the `if let` above and returns early; reaching
            // here means a future refactor broke that invariant. Bail instead
            // of panicking so the safety net stays intact.
            eyre::bail!("internal error: Dl command reached unreachable handler");
        }
        Some(cli::Commands::ProxyTest { proxy }) => {
            return runtime.block_on(proxy_test::run(&proxy));
        }
        None => {}
    }

    let Some(url) = cli.url.as_deref() else {
        let mut cmd = Cli::command();
        cmd.print_help()?;
        eprintln!("\nError: URL is required");
        std::process::exit(1);
    };

    let result = if is_ws {
        runtime.block_on(ws::execute(&cli, url))
    } else {
        runtime.block_on(http::execute(&cli))
    };

    match result {
        Ok(()) => Ok(()),
        Err(e) => {
            tracing::error!("{e:#}");
            std::process::exit(1);
        }
    }
}

async fn handle_dl_command(
    cmd: cli::DlCommands,
    global_retry: u32,
    storage_path: Option<std::path::PathBuf>,
    max_concurrent: Option<usize>,
) -> eyre::Result<()> {
    let mut builder = hpx_dl::DownloadEngine::builder()
        .retry_max_attempts(global_retry)
        // A CLI invocation is normally one download, so the 50 ms idle
        // coalescing window is latency rather than batching. Five ms still
        // batches back-to-back add() calls but removes the visible stall.
        .scheduler_coalesce_delay(Duration::from_millis(5));
    if let Some(path) = storage_path {
        builder = builder.storage_path(path);
    }
    if let Some(max) = max_concurrent {
        builder = builder.max_concurrent(max);
    }
    let engine = builder.build()?;

    match cmd {
        cli::DlCommands::Add {
            url,
            output,
            priority,
            speed_limit,
            checksum,
            mirrors,
            max_connections,
            headers,
            proxy,
            retry,
        } => {
            let destination = output.unwrap_or_else(|| default_download_name(&url));
            let priority = parse_priority(&priority)?;
            let mut builder =
                hpx_dl::DownloadRequest::builder(&url, &destination).priority(priority);
            if let Some(retry) = retry {
                builder = builder.retry_max_attempts(retry);
            }
            if let Some(limit_str) = speed_limit {
                let limit = cli::parse_speed_limit(&limit_str)?;
                builder = builder.speed_limit(limit);
            }
            if let Some(checksum_str) = checksum {
                let spec = cli::parse_checksum(&checksum_str)?;
                builder = builder.checksum(spec);
            }
            if !mirrors.is_empty() {
                builder = builder.mirrors(mirrors);
            }
            if let Some(max) = max_connections {
                builder = builder.max_connections(max);
            }
            for (name, value) in cli::parsed_dl_headers(&headers) {
                builder = builder.header(name, value);
            }
            if let Some(proxy_url) = proxy {
                let config = cli::parse_proxy_config(&proxy_url)?;
                builder = builder.proxy(config);
            }
            let request = builder.build()?;
            // Subscribe before `add`: `add` starts the scheduler, and a fast
            // download (or an immediate failure) can emit its final event
            // before a later subscription exists, leaving the wait loop
            // blocked forever.
            let mut rx = engine.subscribe();
            let id = engine.add(request).await?;
            println!("Added download {id}");

            // Display progress
            let is_terminal = crate::output::is_terminal();
            let mut display = crate::progress::ProgressDisplay::new(is_terminal);
            wait_for_terminal(&engine, &mut rx, id, &mut display).await?;
        }
        cli::DlCommands::Pause { id } => {
            let download_id = id.parse::<uuid::Uuid>().map(hpx_dl::DownloadId::from)?;
            engine.pause(download_id).await?;
            println!("Paused {download_id}");
        }
        cli::DlCommands::Resume { id } => {
            let download_id = id.parse::<uuid::Uuid>().map(hpx_dl::DownloadId::from)?;
            // Subscribe before resuming so a fast terminal event cannot be
            // missed, and wait for the terminal state instead of dropping the
            // engine (which would abort the task and pause the download again).
            let mut rx = engine.subscribe();
            engine.resume(download_id).await?;
            println!("Resumed {download_id}");
            let is_terminal = crate::output::is_terminal();
            let mut display = crate::progress::ProgressDisplay::new(is_terminal);
            wait_for_terminal(&engine, &mut rx, download_id, &mut display).await?;
        }
        cli::DlCommands::Remove { id } => {
            let download_id = id.parse::<uuid::Uuid>().map(hpx_dl::DownloadId::from)?;
            engine.remove(download_id).await?;
            println!("Removed {download_id}");
        }
        cli::DlCommands::List { format } => {
            let downloads = engine.list()?;
            if downloads.is_empty() {
                if matches!(format, cli::OutputFormat::Json) {
                    println!("[]");
                } else {
                    println!("No downloads.");
                }
            } else if matches!(format, cli::OutputFormat::Json) {
                let json = serde_json::to_string(&downloads)?;
                println!("{json}");
            } else {
                for status in &downloads {
                    println!(
                        "{}  {}  {}  {}/{} bytes  {:?}",
                        status.id,
                        status.state,
                        status.url,
                        status.bytes_downloaded,
                        status
                            .total_bytes
                            .map_or_else(|| "?".to_string(), |t| t.to_string()),
                        status.priority,
                    );
                }
            }
        }
        cli::DlCommands::Status { id, format } => {
            let download_id = id.parse::<uuid::Uuid>().map(hpx_dl::DownloadId::from)?;
            let status = engine.status(download_id)?;
            if matches!(format, cli::OutputFormat::Json) {
                let json = serde_json::to_string(&status)?;
                println!("{json}");
            } else {
                println!(
                    "ID:       {}\nURL:      {}\nState:    {}\nProgress: {}/{} bytes\nPriority: {:?}",
                    status.id,
                    status.url,
                    status.state,
                    status.bytes_downloaded,
                    status
                        .total_bytes
                        .map_or_else(|| "?".to_string(), |t| t.to_string()),
                    status.priority,
                );
            }
        }
    }

    engine.shutdown().await?;

    Ok(())
}

/// Whether `event` ends the `dl add` wait for download `id`.
///
/// The engine reports success with `Completed`, not with a `StateChanged`
/// into `Completed`, so that variant must end the wait. Events of other
/// downloads on the shared broadcast channel must not.
async fn wait_for_terminal(
    engine: &hpx_dl::DownloadEngine,
    rx: &mut tokio::sync::broadcast::Receiver<hpx_dl::DownloadEvent>,
    id: hpx_dl::DownloadId,
    display: &mut crate::progress::ProgressDisplay,
) -> eyre::Result<()> {
    loop {
        match rx.recv().await {
            Ok(event) => {
                let final_event = is_final_event(&event, id);
                let failed = matches!(
                    &event,
                    hpx_dl::DownloadEvent::Failed { id: event_id, .. } if *event_id == id
                ) || matches!(
                    &event,
                    hpx_dl::DownloadEvent::StateChanged {
                        id: event_id,
                        state: hpx_dl::DownloadState::Failed,
                    } if *event_id == id
                );
                display.handle_event(event);
                if final_event {
                    return if failed {
                        Err(eyre::eyre!("download {id} failed"))
                    } else {
                        Ok(())
                    };
                }
            }
            // A closed broadcast channel means the engine is gone; reconcile
            // against the persisted status instead of hanging forever.
            Err(tokio::sync::broadcast::error::RecvError::Closed) => {
                return match engine.status(id).map(|status| status.state) {
                    Ok(hpx_dl::DownloadState::Completed) => Ok(()),
                    Ok(hpx_dl::DownloadState::Failed) => Err(eyre::eyre!("download {id} failed")),
                    Ok(state) => Err(eyre::eyre!(
                        "download {id} ended in unexpected state {state:?}"
                    )),
                    Err(error) => Err(eyre::eyre!("download {id}: {error}")),
                };
            }
            // Lagged drops old events, which may have included the terminal
            // event. Reconcile before waiting for another event.
            Err(tokio::sync::broadcast::error::RecvError::Lagged(skipped)) => {
                tracing::debug!(id = %id, skipped, "download event receiver lagged");
                if let Ok(status) = engine.status(id) {
                    match status.state {
                        hpx_dl::DownloadState::Completed => return Ok(()),
                        hpx_dl::DownloadState::Failed => {
                            return Err(eyre::eyre!("download {id} failed"));
                        }
                        _ => {}
                    }
                }
            }
        }
    }
}

fn is_final_event(event: &hpx_dl::DownloadEvent, id: hpx_dl::DownloadId) -> bool {
    match event {
        hpx_dl::DownloadEvent::Completed { id: event_id }
        | hpx_dl::DownloadEvent::Failed { id: event_id, .. }
        | hpx_dl::DownloadEvent::StateChanged {
            id: event_id,
            state: hpx_dl::DownloadState::Completed | hpx_dl::DownloadState::Failed,
        } => *event_id == id,
        _ => false,
    }
}

fn default_download_name(url: &str) -> String {
    let parsed = url::Url::parse(url).ok();
    let candidate = parsed
        .as_ref()
        .and_then(|url| url.path_segments())
        .and_then(|mut segments| segments.next_back())
        .filter(|segment| !segment.is_empty())
        .map(str::to_string);
    candidate
        .or_else(|| parsed.and_then(|url| url.host_str().map(str::to_string)))
        .unwrap_or_else(|| "download".to_string())
}

fn parse_priority(s: &str) -> eyre::Result<hpx_dl::DownloadPriority> {
    match s.to_lowercase().as_str() {
        "low" => Ok(hpx_dl::DownloadPriority::Low),
        "normal" => Ok(hpx_dl::DownloadPriority::Normal),
        "high" => Ok(hpx_dl::DownloadPriority::High),
        "critical" => Ok(hpx_dl::DownloadPriority::Critical),
        other => Err(eyre::eyre!(
            "unknown priority '{other}', expected one of: low, normal, high, critical"
        )),
    }
}

#[cfg(test)]
mod tests {
    use hpx_dl::{DownloadEvent, DownloadId, DownloadState};

    use super::is_final_event;

    #[test]
    fn completed_event_ends_dl_add_wait() {
        let id = DownloadId::new();
        assert!(is_final_event(&DownloadEvent::Completed { id }, id));
    }

    #[test]
    fn failed_events_end_dl_add_wait() {
        let id = DownloadId::new();
        let failed = DownloadEvent::Failed {
            id,
            error: "boom".to_string(),
        };
        assert!(is_final_event(&failed, id));
        let state_failed = DownloadEvent::StateChanged {
            id,
            state: DownloadState::Failed,
        };
        assert!(is_final_event(&state_failed, id));
    }

    #[test]
    fn other_download_events_do_not_end_dl_add_wait() {
        let id = DownloadId::new();
        let other = DownloadId::new();
        assert!(!is_final_event(&DownloadEvent::Completed { id: other }, id));
        let other_failed = DownloadEvent::Failed {
            id: other,
            error: "boom".to_string(),
        };
        assert!(!is_final_event(&other_failed, id));
        let other_state = DownloadEvent::StateChanged {
            id: other,
            state: DownloadState::Completed,
        };
        assert!(!is_final_event(&other_state, id));
    }

    #[test]
    fn non_final_events_do_not_end_dl_add_wait() {
        let id = DownloadId::new();
        assert!(!is_final_event(&DownloadEvent::Started { id }, id));
        let progress = DownloadEvent::Progress {
            id,
            downloaded: 1,
            total: Some(2),
        };
        assert!(!is_final_event(&progress, id));
        let paused = DownloadEvent::StateChanged {
            id,
            state: DownloadState::Paused,
        };
        assert!(!is_final_event(&paused, id));
    }

    #[test]
    fn default_download_name_uses_the_path_segment() {
        use super::default_download_name;
        assert_eq!(
            default_download_name("https://example.com/file.iso?token=secret"),
            "file.iso"
        );
        assert_eq!(
            default_download_name("https://example.com/dir/"),
            "example.com"
        );
        assert_eq!(default_download_name("https://example.com"), "example.com");
    }

    #[test]
    fn negative_speed_limit_is_rejected() {
        use crate::cli::parse_speed_limit;
        assert!(parse_speed_limit("-1MB/s").is_err());
        assert!(parse_speed_limit("nanMB/s").is_err());
    }
}
