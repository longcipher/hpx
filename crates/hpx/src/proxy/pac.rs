//! Proxy Auto-Config (PAC) support.
//!
//! A PAC file is a JavaScript program that defines a `FindProxyForURL`
//! function. The function is called with the request URL and its host, and
//! returns a string such as `"PROXY proxy.local:8080; DIRECT"` that lists
//! the proxies to try, in order.
//!
//! The script is evaluated for every request, because the result can depend
//! on the URL. The standard helper functions are provided as globals.

use std::net::Ipv4Addr;

use http::Uri;
use rquickjs::{
    Context, Ctx, Function, Result as JsResult, Runtime, Value,
    prelude::{Coerced, Func, Rest},
};

// The JavaScript contexts of the PAC scripts, one per thread.
//
// A JavaScript context is not thread safe, so every thread keeps its own.
// The context is created the first time a thread evaluates a script.
thread_local! {
    static PAC_CONTEXTS: std::cell::RefCell<std::collections::HashMap<usize, Context>> =
        std::cell::RefCell::new(std::collections::HashMap::new());
}

/// A PAC rule that is evaluated for every request.
#[derive(Debug, Clone)]
pub(crate) struct PacRule {
    /// Identity token, used for `Hash`/`Eq`.
    ///
    /// A PAC script cannot be compared structurally, so two rules are equal
    /// only when they were created by the same call.
    token: std::sync::Arc<()>,
    /// The script source.
    script: String,
}

impl PacRule {
    /// Compiles the PAC script into a rule.
    pub(crate) fn new(script: &str) -> JsResult<Self> {
        // The script is parsed once, so that a syntax error is reported when
        // the client is built instead of on the first request.
        let runtime = Runtime::new()?;
        let context = Context::full(&runtime)?;
        context.with(|ctx| {
            register_helpers(&ctx)?;
            ctx.eval::<(), _>(script)?;
            Ok::<_, rquickjs::Error>(())
        })?;

        Ok(Self {
            token: std::sync::Arc::new(()),
            script: script.to_owned(),
        })
    }

    /// Selects the proxy for the given destination URI.
    pub(crate) fn select(&self, dst: &Uri) -> Option<Uri> {
        let url = dst.to_string();
        let host = dst.host().unwrap_or_default();
        let key = std::sync::Arc::as_ptr(&self.token) as usize;

        let selected = PAC_CONTEXTS.with(|contexts| {
            let mut contexts = contexts.borrow_mut();
            if let std::collections::hash_map::Entry::Vacant(slot) = contexts.entry(key) {
                let runtime = Runtime::new().ok()?;
                let context = Context::full(&runtime).ok()?;
                context
                    .with(|ctx| -> JsResult<()> {
                        register_helpers(&ctx)?;
                        ctx.eval::<(), _>(self.script.as_bytes())?;
                        Ok(())
                    })
                    .ok()?;
                slot.insert(context);
            }
            let context = contexts.get(&key)?;
            evaluate(context, &url, host)
        })?;

        match selected {
            PacProxy::Http(endpoint) => proxy_uri(&endpoint, "http"),
            PacProxy::Socks(endpoint) => proxy_uri(&endpoint, "socks5"),
        }
    }
}

/// Builds the proxy URI from a PAC endpoint.
///
/// The endpoint is normally `host:port`; a value that already carries a
/// scheme is used as-is.
fn proxy_uri(endpoint: &str, default_scheme: &str) -> Option<Uri> {
    if endpoint.contains("://") {
        Uri::try_from(endpoint.to_owned()).ok()
    } else {
        Uri::try_from(format!("{default_scheme}://{endpoint}")).ok()
    }
}

/// Evaluates the `FindProxyForURL` function of the script.
fn evaluate(context: &Context, url: &str, host: &str) -> Option<PacProxy> {
    context.with(|ctx| {
        let callable = ctx
            .globals()
            .get::<_, Function<'_>>("FindProxyForURL")
            .ok()?;
        let text = callable.call::<_, Coerced<String>>((url, host)).ok()?.0;
        PacResult::parse(&text).proxies.into_iter().next()
    })
}

impl PartialEq for PacRule {
    fn eq(&self, other: &Self) -> bool {
        std::sync::Arc::ptr_eq(&self.token, &other.token)
    }
}

impl Eq for PacRule {}

impl std::hash::Hash for PacRule {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        (std::sync::Arc::as_ptr(&self.token) as usize).hash(state);
    }
}

/// A proxy entry of a PAC result.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum PacProxy {
    /// `PROXY host:port` — an HTTP proxy.
    Http(String),
    /// `SOCKS host:port` — a SOCKS proxy.
    Socks(String),
}

/// The result of evaluating a PAC script.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PacResult {
    /// The proxies to try, in order.
    pub(crate) proxies: Vec<PacProxy>,
}

impl PacResult {
    /// Parses the string returned by `FindProxyForURL`.
    ///
    /// The string is a `;`-separated list of entries such as `PROXY
    /// host:port`, `SOCKS host:port` or `DIRECT`. The `DIRECT` entry means
    /// "connect without a proxy" and ends the list.
    pub(crate) fn parse(result: &str) -> Self {
        let mut proxies = Vec::new();

        for entry in result.split(';') {
            let entry = entry.trim();
            if entry.is_empty() {
                continue;
            }

            let (kind, endpoint) = match entry.split_once(char::is_whitespace) {
                Some((kind, endpoint)) => (kind.trim(), endpoint.trim()),
                None => (entry, ""),
            };

            if kind.eq_ignore_ascii_case("DIRECT") {
                // `DIRECT` ends the list: the remaining entries are only
                // used when the earlier ones fail.
                break;
            }

            if endpoint.is_empty() {
                continue;
            }

            if kind.eq_ignore_ascii_case("PROXY") {
                proxies.push(PacProxy::Http(endpoint.to_owned()));
            } else if kind.eq_ignore_ascii_case("SOCKS") {
                proxies.push(PacProxy::Socks(endpoint.to_owned()));
            }
        }

        Self { proxies }
    }
}

/// Registers the standard PAC helper functions as globals.
fn register_helpers(ctx: &Ctx<'_>) -> JsResult<()> {
    let globals = ctx.globals();

    // `isPlainHostName(host)` — true when the host has no dot.
    globals.set(
        "isPlainHostName",
        Func::from(|host: Coerced<String>| !host.0.contains('.')),
    )?;

    // `dnsDomainIs(host, domain)` — true when the host ends with the domain.
    globals.set(
        "dnsDomainIs",
        Func::from(|host: Coerced<String>, domain: Coerced<String>| {
            host.0
                .to_ascii_lowercase()
                .ends_with(&domain.0.to_ascii_lowercase())
        }),
    )?;

    // `localHostOrDomain(host, hostdom)` — true when the host is the hostdom
    // or a host within it.
    globals.set(
        "localHostOrDomain",
        Func::from(|host: Coerced<String>, hostdom: Coerced<String>| {
            let host = host.0.to_ascii_lowercase();
            let hostdom = hostdom.0.to_ascii_lowercase();
            host == hostdom || host.ends_with(&format!(".{hostdom}"))
        }),
    )?;

    // `isInNet(host, pattern, mask)` — true when the host is an IPv4
    // address inside the network described by the pattern and the mask.
    globals.set(
        "isInNet",
        Func::from(
            |host: Coerced<String>, pattern: Coerced<String>, mask: Coerced<String>| {
                let (Some(host), Some(pattern), Some(mask)) = (
                    host.0.parse::<Ipv4Addr>().ok(),
                    pattern.0.parse::<Ipv4Addr>().ok(),
                    mask.0.parse::<Ipv4Addr>().ok(),
                ) else {
                    return false;
                };
                u32::from(host) & u32::from(mask) == u32::from(pattern) & u32::from(mask)
            },
        ),
    )?;

    // `shExpMatch(str, shexp)` — the shell-style glob match.
    globals.set(
        "shExpMatch",
        Func::from(|value: Coerced<String>, pattern: Coerced<String>| {
            shell_match(&pattern.0, &value.0)
        }),
    )?;

    // `weekdayRange`, `dateRange` and `timeRange` are time dependent. The
    // helpers are provided so that a PAC script using them still runs, but
    // they report that the range does not match.
    for name in ["weekdayRange", "dateRange", "timeRange"] {
        globals.set(name, Func::from(|_args: Rest<Value<'_>>| false))?;
    }

    // `isResolvable` and `dnsResolve` need a name lookup, which cannot be
    // done without blocking. The helpers report that the host does not
    // resolve.
    globals.set("isResolvable", Func::from(|_args: Rest<Value<'_>>| false))?;
    globals.set("dnsResolve", Func::from(null_result))?;
    globals.set("myIpAddress", Func::from(null_result))?;

    Ok(())
}

/// Returns `null` for the PAC helpers that require DNS or local IP lookup.
fn null_result<'js>(ctx: Ctx<'js>, _args: Rest<Value<'js>>) -> Value<'js> {
    Value::new_null(ctx)
}

/// The shell-style glob match used by `shExpMatch`.
///
/// `*` matches any sequence of characters, `?` matches a single character.
fn shell_match(pattern: &str, value: &str) -> bool {
    let pattern: Vec<char> = pattern.chars().collect();
    let value: Vec<char> = value.chars().collect();

    // Iterative matching with backtracking on the `*` wildcards.
    let (mut p, mut v) = (0usize, 0usize);
    let (mut star, mut mark) = (usize::MAX, 0usize);

    while v < value.len() {
        if p < pattern.len() && (pattern[p] == '?' || pattern[p] == value[v]) {
            p += 1;
            v += 1;
        } else if p < pattern.len() && pattern[p] == '*' {
            star = p;
            mark = v;
            p += 1;
        } else if star != usize::MAX {
            p = star + 1;
            mark += 1;
            v = mark;
        } else {
            return false;
        }
    }

    while p < pattern.len() && pattern[p] == '*' {
        p += 1;
    }

    p == pattern.len()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_a_proxy_result() {
        let result = PacResult::parse("PROXY proxy.local:8080");
        assert_eq!(
            result.proxies,
            vec![PacProxy::Http("proxy.local:8080".to_owned())]
        );
    }

    #[test]
    fn parses_a_direct_result() {
        let result = PacResult::parse("DIRECT");
        assert!(result.proxies.is_empty());
    }

    #[test]
    fn parses_a_list_of_proxies() {
        let result = PacResult::parse("PROXY a.local:1; SOCKS b.local:2; DIRECT");
        assert_eq!(
            result.proxies,
            vec![
                PacProxy::Http("a.local:1".to_owned()),
                PacProxy::Socks("b.local:2".to_owned()),
            ]
        );
    }

    #[test]
    fn direct_ends_the_list() {
        let result = PacResult::parse("DIRECT; PROXY a.local:1");
        assert!(result.proxies.is_empty());
    }

    #[test]
    fn matches_shell_patterns() {
        assert!(shell_match("*.example.com", "www.example.com"));
        assert!(!shell_match("*.example.com", "example.com"));
        assert!(shell_match("host?", "host1"));
        assert!(!shell_match("host?", "host12"));
        assert!(!shell_match("*.example.com", "www.example.org"));
    }

    #[test]
    fn evaluates_a_pac_script() {
        let rule = PacRule::new(
            r#"
            function FindProxyForURL(url, host) {
                if (dnsDomainIs(host, "example.com")) {
                    return "PROXY proxy.example.com:8080";
                }
                if (isInNet(host, "10.0.0.0", "255.0.0.0")) {
                    return "DIRECT";
                }
                return "PROXY fallback.local:3128; DIRECT";
            }
            "#,
        )
        .unwrap();

        assert_eq!(
            rule.select(&"http://www.example.com/".parse().unwrap()),
            Some("http://proxy.example.com:8080/".parse().unwrap())
        );
        assert_eq!(rule.select(&"http://10.1.2.3/".parse().unwrap()), None);
        assert_eq!(
            rule.select(&"http://other.local/".parse().unwrap()),
            Some("http://fallback.local:3128/".parse().unwrap())
        );
    }

    #[test]
    fn evaluates_the_standard_helper_functions() {
        let rule = PacRule::new(
            r#"
            function FindProxyForURL(url, host) {
                if (isPlainHostName(host)) return "DIRECT";
                if (localHostOrDomain(host, "example.com")) return "PROXY local:8080";
                if (isInNet(host, "10.0.0.0", "255.0.0.0")) return "PROXY net:8080";
                if (shExpMatch(url, "https://*.org/*")) return "SOCKS socks:1080";
                return "DIRECT";
            }
            "#,
        )
        .unwrap();

        assert_eq!(rule.select(&"http://intranet/".parse().unwrap()), None);
        assert_eq!(
            rule.select(&"http://www.example.com/".parse().unwrap()),
            Some("http://local:8080/".parse().unwrap())
        );
        assert_eq!(
            rule.select(&"http://10.1.2.3/".parse().unwrap()),
            Some("http://net:8080/".parse().unwrap())
        );
        assert_eq!(
            rule.select(&"https://www.example.org/a".parse().unwrap()),
            Some("socks5://socks:1080/".parse().unwrap())
        );
    }

    #[test]
    fn explicit_proxy_scheme_is_preserved() {
        let rule = PacRule::new(
            r#"
            function FindProxyForURL(url, host) {
                return "PROXY https://proxy.local:8080";
            }
            "#,
        )
        .unwrap();

        assert_eq!(
            rule.select(&"http://explicit.local/".parse().unwrap()),
            Some("https://proxy.local:8080/".parse().unwrap())
        );
    }

    #[test]
    fn reports_a_script_without_the_entry_point() {
        let rule = PacRule::new("var x = 1;").unwrap();
        assert_eq!(rule.select(&"http://example.com/".parse().unwrap()), None);
    }

    #[test]
    fn reports_a_broken_script() {
        assert!(PacRule::new("this is not javascript {{{").is_err());
    }
}
