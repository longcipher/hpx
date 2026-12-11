use clap::{Parser, ValueEnum};
use hpx_browser::stealth::StealthProfile;

#[derive(Clone, Copy, Debug, Default, ValueEnum)]
pub(crate) enum ProfileArg {
    #[default]
    Chrome,
    Firefox,
    Safari,
}

impl ProfileArg {
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::Chrome => "chrome",
            Self::Firefox => "firefox",
            Self::Safari => "safari",
        }
    }

    pub(crate) fn stealth_profile(self) -> StealthProfile {
        match self {
            Self::Chrome => StealthProfile::default(),
            Self::Firefox => hpx_browser::stealth::firefox_135_macos(),
            Self::Safari => hpx_browser::stealth::iphone_15_pro_safari_18(),
        }
    }
}

#[derive(Clone, Debug, Parser)]
#[command(
    name = "hpxless",
    about = "CDP-compatible browser server for Puppeteer/Playwright"
)]
pub(crate) struct Cli {
    /// WebSocket port for CDP server
    #[arg(long, default_value_t = 9222, env = "HPXLESS_PORT")]
    pub(crate) port: u16,

    /// Enable stealth mode (anti-detection)
    #[arg(long, default_value_t = false)]
    pub(crate) stealth: bool,

    /// Run the stdio MCP server instead of the CDP server
    #[arg(long, default_value_t = false)]
    pub(crate) mcp: bool,

    /// Browser profile to emulate
    #[arg(long, value_enum, default_value_t)]
    pub(crate) profile: ProfileArg,

    /// Proxy URL (e.g. http://127.0.0.1:8080)
    #[arg(long, env = "HPXLESS_PROXY")]
    pub(crate) proxy: Option<String>,

    /// URL patterns to block (repeatable)
    #[arg(long = "block", value_delimiter = ',')]
    pub(crate) block: Vec<String>,

    /// Allow loopback / private-network navigations
    #[arg(long, default_value_t = false, env = "HPXLESS_ALLOW_PRIVATE_NETWORK")]
    pub(crate) allow_private_network: bool,

    /// Number of worker processes for the CDP load balancer
    #[arg(long, default_value_t = 1, env = "HPXLESS_WORKERS")]
    pub(crate) workers: u16,

    /// Internal: run a single worker behind the load balancer
    #[arg(long, hide = true, default_value_t = false)]
    pub(crate) worker: bool,

    /// Internal: public port advertised by a worker behind the load balancer
    #[arg(long, hide = true)]
    pub(crate) advertise_port: Option<u16>,

    /// Maximum simultaneous CDP connections per worker
    #[arg(long, default_value_t = 64, env = "HPXLESS_MAX_CONNECTIONS")]
    pub(crate) max_connections: usize,

    /// Recycle a worker after N connections (requires --workers > 1)
    #[arg(long, env = "HPXLESS_WORKER_MAX_CONNECTIONS")]
    pub(crate) worker_max_connections: Option<usize>,

    /// Recycle a worker above this resident memory in MB (requires --workers > 1)
    #[arg(long, env = "HPXLESS_WORKER_MAX_RSS")]
    pub(crate) worker_max_rss: Option<u64>,

    /// Recycle a worker after this many seconds (requires --workers > 1)
    #[arg(long, env = "HPXLESS_WORKER_MAX_AGE")]
    pub(crate) worker_max_age: Option<u64>,

    /// Seconds a replaced worker may drain live connections before it is killed
    #[arg(long, default_value_t = 120, env = "HPXLESS_WORKER_DRAIN_TIMEOUT")]
    pub(crate) worker_drain_timeout: u64,

    /// Per-CDP-command timeout in seconds
    #[arg(long, default_value_t = 30, env = "HPXLESS_COMMAND_TIMEOUT_SECS")]
    pub(crate) command_timeout: u64,

    /// URL to navigate on connect
    #[arg(long)]
    pub(crate) url: Option<String>,

    /// Log level (trace, debug, info, warn, error)
    #[arg(long, default_value = "info", env = "HPXLESS_LOG_LEVEL")]
    pub(crate) log_level: String,
}

impl Cli {
    /// Parse `--proxy` into a [`hpx::Proxy`].
    pub(crate) fn proxy_config(&self) -> eyre::Result<Option<hpx::Proxy>> {
        match &self.proxy {
            Some(url) => Ok(Some(hpx::Proxy::all(url.as_str())?)),
            None => Ok(None),
        }
    }

    /// Parse `--block` entries into [`hpx_browser::resource_loader::ResourceType`]s.
    pub(crate) fn block_types(
        &self,
    ) -> eyre::Result<std::collections::HashSet<hpx_browser::resource_loader::ResourceType>> {
        use hpx_browser::resource_loader::ResourceType;
        let mut set = std::collections::HashSet::new();
        for name in &self.block {
            match ResourceType::from_name(name) {
                Some(rt) => {
                    set.insert(rt);
                }
                None => {
                    return Err(eyre::eyre!(
                        "unknown resource type '{name}' (expected one of: stylesheet, script, image, font, media)"
                    ));
                }
            }
        }
        Ok(set)
    }

    pub(crate) fn stealth_profile(&self) -> Option<StealthProfile> {
        self.stealth.then(|| self.profile.stealth_profile())
    }
}

/// Mask the userinfo of a proxy URL for display, so the startup banner never
/// prints a credential: `http://user:secret@host:8080` becomes
/// `http://***@host:8080`.
///
/// The whole userinfo is masked, not only the password, because some proxy
/// services put the API key in the username.
pub(crate) fn redact_proxy_url(raw: &str) -> String {
    // The authority starts after `scheme://` and ends at the first `/`, `?`,
    // `#` or `\`; its userinfo ends at the last `@` inside it. That matches
    // the WHATWG URL parser `hpx::Proxy::all` falls back to, so a password
    // with a raw `@` is masked whole.
    let authority_start = raw.find("://").map_or(0, |i| i + "://".len());
    let (scheme_prefix, rest) = raw.split_at(authority_start);
    let authority_len = rest.find(['/', '?', '#', '\\']).unwrap_or(rest.len());
    match rest[..authority_len].rfind('@') {
        Some(at) => {
            // `host_onwards` keeps the `@`.
            let host_onwards = &rest[at..];
            format!("{scheme_prefix}***{host_onwards}")
        }
        None => raw.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use clap::Parser;

    use super::*;

    #[test]
    fn parse_proxy_socks5() {
        let cli = Cli::parse_from(["hpxless", "--proxy", "socks5://127.0.0.1:1080"]);
        let proxy = cli.proxy_config().unwrap().expect("proxy should be set");
        drop(proxy);
    }

    #[test]
    fn parse_proxy_http() {
        let cli = Cli::parse_from(["hpxless", "--proxy", "http://127.0.0.1:8080"]);
        let proxy = cli.proxy_config().unwrap().expect("proxy should be set");
        drop(proxy);
    }

    #[test]
    fn parse_proxy_https() {
        let cli = Cli::parse_from(["hpxless", "--proxy", "https://127.0.0.1:8443"]);
        let proxy = cli.proxy_config().unwrap().expect("proxy should be set");
        drop(proxy);
    }

    #[test]
    fn redact_proxy_url_masks_userinfo() {
        // Regression: the startup banner printed `--proxy` verbatim,
        // password included.
        assert_eq!(
            redact_proxy_url("http://user:secret@127.0.0.1:8080"),
            "http://***@127.0.0.1:8080"
        );
        assert_eq!(
            redact_proxy_url("socks5://user:secret@[::1]:1080/"),
            "socks5://***@[::1]:1080/"
        );
        assert_eq!(
            redact_proxy_url("http://user:se@cret@proxy.local:8080"),
            "http://***@proxy.local:8080"
        );
        assert_eq!(
            redact_proxy_url("http://apikey@proxy.local:8080"),
            "http://***@proxy.local:8080"
        );
        assert_eq!(
            redact_proxy_url("http://127.0.0.1:8080"),
            "http://127.0.0.1:8080"
        );
        assert_eq!(
            redact_proxy_url("http://proxy.local:8080/a@b"),
            "http://proxy.local:8080/a@b"
        );
    }

    #[test]
    fn no_proxy() {
        let cli = Cli::parse_from(["hpxless"]);
        assert!(cli.proxy_config().unwrap().is_none());
    }

    #[test]
    fn chrome_profile_maps_to_default() {
        let p = ProfileArg::Chrome.stealth_profile();
        assert_eq!(p.browser_name, "Chrome");
        assert!(p.validate().is_ok(), "{:?}", p.validate());
    }

    #[test]
    fn firefox_profile_maps_correctly() {
        let p = ProfileArg::Firefox.stealth_profile();
        assert_eq!(p.browser_name, "Firefox");
        assert!(p.validate().is_ok(), "{:?}", p.validate());
    }

    #[test]
    fn safari_profile_maps_correctly() {
        let p = ProfileArg::Safari.stealth_profile();
        assert_eq!(p.browser_name, "Safari");
        assert!(p.validate().is_ok(), "{:?}", p.validate());
    }

    #[test]
    fn stealth_disabled_returns_none() {
        let cli = Cli::parse_from(["hpxless"]);
        assert!(!cli.stealth);
        assert!(cli.stealth_profile().is_none());
    }

    #[test]
    fn stealth_enabled_returns_some() {
        let cli = Cli::parse_from(["hpxless", "--stealth"]);
        assert!(cli.stealth);
        let profile = cli.stealth_profile().expect("should have profile");
        assert_eq!(profile.browser_name, "Chrome"); // default profile
    }

    #[test]
    fn stealth_with_explicit_firefox_profile() {
        let cli = Cli::parse_from(["hpxless", "--stealth", "--profile", "firefox"]);
        let profile = cli.stealth_profile().expect("should have profile");
        assert_eq!(profile.browser_name, "Firefox");
    }

    #[test]
    fn block_parses_resource_types() {
        let cli = Cli::parse_from(["hpxless", "--block", "image,script"]);
        let types = cli.block_types().unwrap();
        assert_eq!(types.len(), 2);
        assert!(types.contains(&hpx_browser::resource_loader::ResourceType::Image));
        assert!(types.contains(&hpx_browser::resource_loader::ResourceType::Script));
    }

    #[test]
    fn block_rejects_unknown_type() {
        let cli = Cli::parse_from(["hpxless", "--block", "nope"]);
        assert!(cli.block_types().is_err());
    }

    #[test]
    fn block_empty_is_empty_set() {
        let cli = Cli::parse_from(["hpxless"]);
        assert!(cli.block_types().unwrap().is_empty());
    }

    #[test]
    fn block_aliases_css_and_img() {
        let cli = Cli::parse_from(["hpxless", "--block", "css", "--block", "img"]);
        let types = cli.block_types().unwrap();
        assert!(types.contains(&hpx_browser::resource_loader::ResourceType::Stylesheet));
        assert!(types.contains(&hpx_browser::resource_loader::ResourceType::Image));
    }
}
