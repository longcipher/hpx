//! `hpx-mcp` — stdio MCP server for hpx-browser.

use std::time::Duration;

use clap::Parser;
use hpx_browser::stealth::StealthProfile;
use hpx_mcp::{McpOptions, run_stdio};

#[derive(Debug, Parser)]
#[command(name = "hpx-mcp", about = "MCP server for hpx-browser")]
struct Cli {
    /// Enable stealth globals.
    #[arg(long)]
    stealth: bool,
    /// Allow loopback/private-network navigation.
    #[arg(long)]
    allow_private_network: bool,
    /// Navigation timeout in seconds.
    #[arg(long, default_value_t = 30)]
    timeout: u64,
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let cli = Cli::parse();
    tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
        .init();
    let options = McpOptions {
        stealth: cli.stealth,
        profile: cli.stealth.then(StealthProfile::default),
        allow_private_network: cli.allow_private_network,
        navigation_timeout: Duration::from_secs(cli.timeout),
    };
    Box::pin(run_stdio(options)).await
}
