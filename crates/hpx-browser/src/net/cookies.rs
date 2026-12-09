//! RFC 6265 cookie jar with domain scoping, expiry, host-only semantics,
//! Public Suffix List enforcement, and JSON persistence.

use std::{
    collections::HashMap,
    sync::{Arc, OnceLock},
};

use publicsuffix::{List as PslList, Psl};
use serde::{Deserialize, Serialize};
use url::Url;

/// Maximum cookies stored for one domain (browser-like bound).
const MAX_COOKIES_PER_DOMAIN: usize = 180;
/// Maximum cookies stored in one jar.
const MAX_COOKIES_TOTAL: usize = 3000;

/// Mozilla Public Suffix List, parsed once per process.
static PSL: OnceLock<Arc<PslList>> = OnceLock::new();

fn shared_psl() -> Arc<PslList> {
    PSL.get_or_init(|| {
        let list =
            PslList::from_bytes(include_bytes!("public_suffix_list.dat")).unwrap_or_default();
        Arc::new(list)
    })
    .clone()
}

/// A cookie jar that stores cookies per `(domain, path, name)`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CookieJar {
    /// Cookies keyed by domain -> path -> name -> Cookie.
    cookies: HashMap<String, HashMap<String, HashMap<String, Cookie>>>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Cookie {
    name: String,
    value: String,
    path: String,
    /// Domain= attribute (leading dot stripped, lowercased). None = host-only.
    #[serde(default)]
    domain: Option<String>,
    secure: bool,
    http_only: bool,
    /// Expiry as unix timestamp. None = session cookie.
    expires: Option<u64>,
    /// Creation time, used to order equal-length paths (RFC 6265 §5.4).
    #[serde(default)]
    created: u64,
    /// Whether the `Path` attribute was explicitly present and valid.
    #[serde(default)]
    path_explicit: bool,
    /// `SameSite=None`; requires `Secure`.
    #[serde(default)]
    same_site_none: bool,
}

/// A public, CDP-serialisable view of one stored cookie.
#[derive(Debug, Clone, Serialize)]
pub struct CookieSnapshot {
    /// Cookie name.
    pub name: String,
    /// Cookie value.
    pub value: String,
    /// Domain attribute (leading dot stripped).
    pub domain: String,
    /// Path attribute.
    pub path: String,
    /// Secure flag.
    pub secure: bool,
    /// HttpOnly flag.
    pub http_only: bool,
    /// Expiry as a Unix timestamp; `None` for a session cookie.
    pub expires: Option<u64>,
}

impl CookieJar {
    pub fn new() -> Self {
        Self::default()
    }

    /// Snapshot every stored cookie (CDP `Network.getAllCookies`).
    #[must_use]
    pub fn all_snapshots(&self) -> Vec<CookieSnapshot> {
        let now = unix_now();
        let mut out = Vec::new();
        for (domain, paths) in &self.cookies {
            for (path, cookies) in paths {
                for cookie in cookies.values() {
                    if cookie.expires.is_some_and(|expires| expires <= now) {
                        continue;
                    }
                    out.push(snapshot(cookie, domain, path));
                }
            }
        }
        out
    }

    /// Snapshot cookies visible to `url` (CDP `Network.getCookies`).
    #[must_use]
    pub fn snapshots_for(&self, url: &Url) -> Vec<CookieSnapshot> {
        let Some(request_domain) = canonical_host(url) else {
            return Vec::new();
        };
        let is_secure = url.scheme() == "https";
        let now = unix_now();
        let mut out = Vec::new();
        for (stored_domain, paths) in &self.cookies {
            if !domain_matches(&request_domain, stored_domain) {
                continue;
            }
            let exact_host = request_domain == *stored_domain;
            for (stored_path, cookies) in paths {
                if !path_matches(url.path(), stored_path) {
                    continue;
                }
                for cookie in cookies.values() {
                    if cookie.domain.is_none() && !exact_host {
                        continue;
                    }
                    if cookie.secure && !is_secure {
                        continue;
                    }
                    if cookie.expires.is_some_and(|expires| expires <= now) {
                        continue;
                    }
                    out.push(snapshot(cookie, stored_domain, stored_path));
                }
            }
        }
        out.sort_by(|a, b| {
            b.path
                .len()
                .cmp(&a.path.len())
                .then_with(|| a.name.cmp(&b.name))
        });
        out
    }

    /// Total cookie count across all domains.
    pub fn cookie_count(&self) -> usize {
        self.cookies
            .values()
            .flat_map(HashMap::values)
            .map(HashMap::len)
            .sum()
    }

    /// Parse and store cookies from Set-Cookie response headers.
    pub fn set_cookies(&mut self, url: &Url, set_cookie_headers: &[String]) {
        let Some(request_domain) = canonical_host(url) else {
            return;
        };
        let default_path = default_path(url.path());
        let secure_origin = url.scheme() == "https";
        let now = unix_now();

        for header in set_cookie_headers {
            let Some(mut cookie) = parse_set_cookie(header, &request_domain, &default_path) else {
                continue;
            };

            // RFC 6265bis §4.1.3 cookie prefixes.
            if cookie.name.starts_with("__Secure-") && (!cookie.secure || !secure_origin) {
                continue;
            }
            if cookie.name.starts_with("__Host-")
                && (!cookie.secure
                    || !secure_origin
                    || cookie.domain.is_some()
                    || !cookie.path_explicit
                    || cookie.path != "/")
            {
                continue;
            }
            // RFC 6265bis §5.4: SameSite=None requires Secure.
            if cookie.same_site_none && !cookie.secure {
                continue;
            }

            // RFC 6265 §5.3 step 5: reject a Domain attribute that is a public
            // suffix unless it is exactly the request host (then host-only).
            if let Some(domain) = &cookie.domain {
                if is_public_suffix(domain) {
                    if domain != &request_domain {
                        continue;
                    }
                    cookie.domain = None;
                } else if !domain_matches(&request_domain, domain) {
                    continue;
                }
            }

            let store_domain = cookie
                .domain
                .clone()
                .unwrap_or_else(|| request_domain.clone());
            let path = cookie.path.clone();

            // Max-Age takes precedence over Expires (RFC 6265 §5.3 step 3).
            let expired = cookie.expires.is_some_and(|expires| expires <= now);
            if expired {
                self.remove_matching(&store_domain, &path, &cookie.name);
                continue;
            }

            cookie.created = now;
            self.cookies
                .entry(store_domain)
                .or_default()
                .entry(path)
                .or_default()
                .insert(cookie.name.clone(), cookie);
            self.enforce_limits();
        }
    }

    /// Get the Cookie header value for a given URL.
    pub fn cookies_for(&self, url: &Url) -> Option<String> {
        let request_domain = canonical_host(url)?;
        let is_secure = url.scheme() == "https";
        let now = unix_now();

        let mut pairs = Vec::new();
        for (stored_domain, paths) in &self.cookies {
            if !domain_matches(&request_domain, stored_domain) {
                continue;
            }
            let exact_host = request_domain == *stored_domain;
            for (stored_path, cookies) in paths {
                if !path_matches(url.path(), stored_path) {
                    continue;
                }
                for cookie in cookies.values() {
                    if cookie.domain.is_none() && !exact_host {
                        continue;
                    }
                    if cookie.secure && !is_secure {
                        continue;
                    }
                    if cookie.expires.is_some_and(|expires| expires <= now) {
                        continue;
                    }
                    pairs.push((
                        stored_path.len(),
                        cookie.created,
                        cookie.name.clone(),
                        format!("{}={}", cookie.name, cookie.value),
                    ));
                }
            }
        }
        if pairs.is_empty() {
            return None;
        }
        pairs.sort_by(|a, b| {
            b.0.cmp(&a.0)
                .then_with(|| a.1.cmp(&b.1))
                .then_with(|| a.2.cmp(&b.2))
        });
        Some(
            pairs
                .into_iter()
                .map(|(_, _, _, value)| value)
                .collect::<Vec<_>>()
                .join("; "),
        )
    }

    /// Persist the jar to a JSON file. Atomic via tempfile + rename.
    pub fn save_to_file(&self, path: &std::path::Path) -> std::io::Result<()> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let json = serde_json::to_string(self).map_err(std::io::Error::other)?;
        let tmp = path.with_extension("tmp");
        std::fs::write(&tmp, json)?;
        std::fs::rename(&tmp, path)?;
        Ok(())
    }

    /// Load a jar from a JSON file. Empty jar if file doesn't exist.
    pub fn load_from_file(path: &std::path::Path) -> std::io::Result<Self> {
        if !path.exists() {
            return Ok(Self::default());
        }
        let bytes = std::fs::read(path)?;
        serde_json::from_slice(&bytes).map_err(std::io::Error::other)
    }

    /// Remove all cookies whose domain is a suffix match of `target_domain`.
    pub fn clear_for_domain(&mut self, target_domain: &str) -> usize {
        let target = target_domain.trim_start_matches('.').to_ascii_lowercase();
        let before = self.cookie_count();
        self.cookies
            .retain(|stored, _| !domain_matches(stored, &target));
        before - self.cookie_count()
    }

    fn remove_matching(&mut self, domain: &str, path: &str, name: &str) {
        if let Some(paths) = self.cookies.get_mut(domain)
            && let Some(cookies) = paths.get_mut(path)
        {
            cookies.remove(name);
            if cookies.is_empty() {
                paths.remove(path);
            }
        }
    }

    fn enforce_limits(&mut self) {
        loop {
            let total = self.cookie_count();
            let max_domain = self
                .cookies
                .values()
                .map(|paths| paths.values().map(HashMap::len).sum::<usize>())
                .max()
                .unwrap_or(0);
            if total <= MAX_COOKIES_TOTAL && max_domain <= MAX_COOKIES_PER_DOMAIN {
                return;
            }
            let over_domain = max_domain > MAX_COOKIES_PER_DOMAIN;
            let victim = self
                .cookies
                .iter()
                .filter(|(domain, _)| {
                    !over_domain
                        || self.cookies.get(*domain).is_some_and(|paths| {
                            paths.values().map(HashMap::len).sum::<usize>() > MAX_COOKIES_PER_DOMAIN
                        })
                })
                .flat_map(|(domain, paths)| {
                    paths.iter().flat_map(move |(path, cookies)| {
                        cookies
                            .values()
                            .map(move |cookie| (domain.clone(), path.clone(), cookie))
                    })
                })
                .min_by_key(|(_, _, cookie)| cookie.created)
                .map(|(domain, path, cookie)| (domain, path, cookie.name.clone()));
            let Some((domain, path, name)) = victim else {
                return;
            };
            self.remove_matching(&domain, &path, &name);
        }
    }
}

fn snapshot(cookie: &Cookie, domain: &str, path: &str) -> CookieSnapshot {
    CookieSnapshot {
        name: cookie.name.clone(),
        value: cookie.value.clone(),
        domain: cookie.domain.clone().unwrap_or_else(|| domain.to_string()),
        path: path.to_string(),
        secure: cookie.secure,
        http_only: cookie.http_only,
        expires: cookie.expires,
    }
}

/// Canonical host for storage/lookup: lowercase, no IPv6 brackets, no
/// trailing dot.
fn canonical_host(url: &Url) -> Option<String> {
    let host = url.host_str()?;
    let host = normalize_host(host);
    (!host.is_empty()).then_some(host)
}

fn normalize_host(h: &str) -> String {
    h.trim_start_matches('[')
        .trim_end_matches(']')
        .trim_end_matches('.')
        .trim_start_matches('.')
        .to_lowercase()
}

fn domain_matches(request_domain: &str, cookie_domain: &str) -> bool {
    let r = normalize_host(request_domain);
    let c = normalize_host(cookie_domain);
    !c.is_empty() && (r == c || r.ends_with(&format!(".{c}")))
}

/// RFC 6265 §5.1.4 default-path.
fn default_path(path: &str) -> String {
    if !path.starts_with('/') {
        return "/".to_string();
    }
    match path.rfind('/') {
        Some(0) => "/".to_string(),
        Some(index) => path[..index].to_string(),
        None => "/".to_string(),
    }
}

/// RFC 6265 §5.1.4 path-match.
fn path_matches(request_path: &str, cookie_path: &str) -> bool {
    if request_path == cookie_path {
        return true;
    }
    request_path.starts_with(cookie_path)
        && (cookie_path.ends_with('/')
            || request_path.as_bytes().get(cookie_path.len()) == Some(&b'/'))
}

fn is_public_suffix(domain: &str) -> bool {
    let psl = shared_psl();
    psl.suffix(domain.as_bytes())
        .is_some_and(|suffix| suffix == domain)
}

fn unix_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Parse cookie `Expires=` HTTP-date into a unix timestamp.
fn parse_http_date(s: &str) -> Option<u64> {
    let s = s.trim();
    const FORMATS: &[&str] = &[
        "%a, %d %b %Y %H:%M:%S GMT",
        "%a, %d-%b-%y %H:%M:%S GMT",
        "%a, %d-%b-%Y %H:%M:%S GMT",
        "%A, %d-%b-%y %H:%M:%S GMT",
        "%a %b %e %H:%M:%S %Y",
    ];
    for f in FORMATS {
        if let Ok(dt) = jiff::civil::DateTime::strptime(f, s) {
            if let Ok(zoned) = dt.to_zoned_datetime(jiff::tz::TimeZone::UTC) {
                let secs = zoned.timestamp().as_second();
                if secs >= 0 {
                    return Some(secs as u64);
                }
            }
        }
    }
    jiff::fmt::rfc2822::parse(s)
        .ok()
        .map(|zoned| zoned.timestamp().as_second().max(0) as u64)
}

/// Parse a Set-Cookie header value into a Cookie.
fn parse_set_cookie(header: &str, request_domain: &str, default_path: &str) -> Option<Cookie> {
    let mut parts = header.split(';');

    let name_value = parts.next()?.trim();
    let (name, value) = name_value.split_once('=')?;
    let name = name.trim().to_string();
    let value = value.trim().to_string();

    if name.is_empty() {
        return None;
    }

    let mut path = default_path.to_string();
    let mut path_explicit = false;
    let mut domain: Option<String> = None;
    let mut secure = false;
    let mut http_only = false;
    let mut same_site_none = false;
    let mut max_age: Option<i64> = None;
    let mut expires_str: Option<String> = None;

    for attr in parts {
        let attr = attr.trim();
        let (attr_name, attr_value) = attr
            .split_once('=')
            .map(|(n, v)| (n.trim().to_lowercase(), Some(v.trim())))
            .unwrap_or_else(|| (attr.to_lowercase(), None));

        match attr_name.as_str() {
            "path" => {
                if let Some(v) = attr_value
                    && v.starts_with('/')
                {
                    path = v.to_string();
                    path_explicit = true;
                }
            }
            "max-age" => {
                if let Some(v) = attr_value {
                    max_age = v.parse::<i64>().ok();
                }
            }
            "expires" => {
                if let Some(v) = attr_value {
                    expires_str = Some(v.to_string());
                }
            }
            "domain" => {
                if let Some(v) = attr_value {
                    let raw = v.trim();
                    if raw.is_empty() || raw.ends_with('.') {
                        return None;
                    }
                    let v = normalize_host(raw);
                    if v.is_empty() || v.ends_with('.') {
                        return None;
                    }
                    if domain_matches(request_domain, &v) {
                        domain = Some(v);
                    } else {
                        return None; // cross-origin reject
                    }
                }
            }
            "secure" => secure = true,
            "httponly" => http_only = true,
            "samesite" => {
                if attr_value.is_some_and(|value| value.eq_ignore_ascii_case("none")) {
                    same_site_none = true;
                }
            }
            _ => {}
        }
    }

    let now = unix_now();
    let expires: Option<u64> = if let Some(ma) = max_age {
        if ma <= 0 {
            Some(0)
        } else {
            Some(now.saturating_add(ma as u64))
        }
    } else if let Some(es) = &expires_str {
        parse_http_date(es)
    } else {
        None
    };

    Some(Cookie {
        name,
        value,
        path,
        domain,
        secure,
        http_only,
        expires,
        created: now,
        path_explicit,
        same_site_none,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn set_and_get_cookie() {
        let mut jar = CookieJar::new();
        let url = Url::parse("https://example.com/path").unwrap();
        jar.set_cookies(&url, &["session=abc123; Path=/; Secure".to_string()]);
        assert_eq!(jar.cookies_for(&url), Some("session=abc123".to_string()));
    }

    #[test]
    fn no_cookies_for_different_domain() {
        let mut jar = CookieJar::new();
        let url1 = Url::parse("https://example.com/").unwrap();
        let url2 = Url::parse("https://other.com/").unwrap();
        jar.set_cookies(&url1, &["key=val".to_string()]);
        assert!(jar.cookies_for(&url2).is_none());
    }

    #[test]
    fn secure_cookie_not_sent_over_http() {
        let mut jar = CookieJar::new();
        let https_url = Url::parse("https://example.com/").unwrap();
        let http_url = Url::parse("http://example.com/").unwrap();
        jar.set_cookies(&https_url, &["token=secret; Secure".to_string()]);
        assert!(jar.cookies_for(&https_url).is_some());
        assert!(jar.cookies_for(&http_url).is_none());
    }

    #[test]
    fn domain_attribute_carries_to_parent() {
        let mut jar = CookieJar::new();
        let set_url = Url::parse("https://e.mail.ru/login").unwrap();
        jar.set_cookies(&set_url, &["t=hash; Domain=.mail.ru; Path=/".to_string()]);
        let parent = Url::parse("https://mail.ru/?afterReload").unwrap();
        assert_eq!(jar.cookies_for(&parent), Some("t=hash".to_string()));
    }

    #[test]
    fn domain_attribute_carries_to_sibling_subdomain() {
        let mut jar = CookieJar::new();
        let set_url = Url::parse("https://e.mail.ru/").unwrap();
        jar.set_cookies(&set_url, &["t=v; Domain=mail.ru".to_string()]);
        let sibling = Url::parse("https://m.mail.ru/").unwrap();
        assert_eq!(jar.cookies_for(&sibling), Some("t=v".to_string()));
    }

    #[test]
    fn domain_attribute_rejects_unrelated_origin() {
        let mut jar = CookieJar::new();
        let set_url = Url::parse("https://e.mail.ru/").unwrap();
        jar.set_cookies(&set_url, &["evil=1; Domain=evil.com".to_string()]);
        let evil = Url::parse("https://evil.com/").unwrap();
        assert!(jar.cookies_for(&evil).is_none());
        assert!(jar.cookies_for(&set_url).is_none());
    }

    #[test]
    fn host_only_cookie_does_not_carry_to_parent() {
        let mut jar = CookieJar::new();
        let set_url = Url::parse("https://e.mail.ru/").unwrap();
        jar.set_cookies(&set_url, &["s=1".to_string()]);
        let parent = Url::parse("https://mail.ru/").unwrap();
        assert!(jar.cookies_for(&parent).is_none());
        assert_eq!(jar.cookies_for(&set_url), Some("s=1".to_string()));
    }

    #[test]
    fn domain_attribute_strips_leading_dot() {
        let mut jar1 = CookieJar::new();
        let mut jar2 = CookieJar::new();
        let url = Url::parse("https://e.mail.ru/").unwrap();
        jar1.set_cookies(&url, &["t=1; Domain=.mail.ru".to_string()]);
        jar2.set_cookies(&url, &["t=1; Domain=mail.ru".to_string()]);
        let parent = Url::parse("https://mail.ru/").unwrap();
        assert_eq!(jar1.cookies_for(&parent), jar2.cookies_for(&parent));
        assert_eq!(jar1.cookies_for(&parent), Some("t=1".to_string()));
    }

    #[test]
    fn domain_matches_helper() {
        assert!(domain_matches("e.mail.ru", "mail.ru"));
        assert!(domain_matches("mail.ru", "mail.ru"));
        assert!(domain_matches("a.b.c.example.com", "example.com"));
        assert!(domain_matches("e.mail.ru", ".mail.ru"));
        assert!(!domain_matches("mail.ru", "e.mail.ru"));
        assert!(!domain_matches("evilmail.ru", "mail.ru"));
        assert!(!domain_matches("mail.ru", "evil.com"));
    }

    #[test]
    fn clear_for_domain_evicts_exact_and_subdomains() {
        let mut jar = CookieJar::new();
        let twitter = Url::parse("https://twitter.com/").unwrap();
        let mobile_twitter = Url::parse("https://mobile.twitter.com/").unwrap();
        let x = Url::parse("https://x.com/").unwrap();
        let other = Url::parse("https://example.com/").unwrap();

        jar.set_cookies(
            &twitter,
            &["guest_id=v1%3A123; Domain=.twitter.com".to_string()],
        );
        jar.set_cookies(&mobile_twitter, &["mobile_pref=dark".to_string()]);
        jar.set_cookies(&x, &["ct0=xyz".to_string()]);
        jar.set_cookies(&other, &["session=abc".to_string()]);

        let evicted = jar.clear_for_domain("twitter.com");
        assert_eq!(evicted, 2);
        assert!(jar.cookies_for(&x).is_some());
        assert!(jar.cookies_for(&other).is_some());
        assert!(jar.cookies_for(&twitter).is_none());
        assert!(jar.cookies_for(&mobile_twitter).is_none());
    }

    #[test]
    fn expired_set_cookie_deletes_instead_of_storing_empty() {
        let imdb = Url::parse("https://www.imdb.com/").unwrap();
        let mut jar = CookieJar::new();
        jar.set_cookies(
            &imdb,
            &[
                "aws-waf-token=; Path=/; Domain=www.imdb.com; Expires=Thu, 01 Jan 1970 00:00:01 GMT"
                    .to_string(),
                "aws-waf-token=; Path=/; Domain=imdb.com; Expires=Thu, 01 Jan 1970 00:00:01 GMT"
                    .to_string(),
            ],
        );
        assert!(jar.cookies_for(&imdb).is_none());
        jar.set_cookies(&imdb, &["aws-waf-token=REALTOKEN123; Path=/".to_string()]);
        assert_eq!(
            jar.cookies_for(&imdb).unwrap_or_default(),
            "aws-waf-token=REALTOKEN123"
        );
    }

    #[test]
    fn expires_2digit_year_stored_not_deleted() {
        let ts = parse_http_date("Mon, 31-May-27 00:05:44 GMT");
        assert!(ts.is_some() && ts.unwrap() > 1_800_000_000);
        assert!(parse_http_date("Wed, 09 Jun 2027 10:18:14 GMT").is_some());
    }

    #[test]
    fn persistence_round_trip() {
        let dir = std::env::temp_dir().join("hpx_browser_cookie_test");
        let path = dir.join("cookies.json");
        let mut jar = CookieJar::new();
        let url = Url::parse("https://example.com/").unwrap();
        jar.set_cookies(&url, &["k=v; Path=/".to_string()]);
        jar.save_to_file(&path).unwrap();
        let loaded = CookieJar::load_from_file(&path).unwrap();
        assert_eq!(loaded.cookies_for(&url), Some("k=v".to_string()));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn rejects_public_suffix_domain() {
        let mut jar = CookieJar::new();
        let origin = Url::parse("https://evil.github.io/").unwrap();
        jar.set_cookies(&origin, &["a=1; Domain=io".to_string()]);
        let victim = Url::parse("https://bank.io/").unwrap();
        assert!(jar.cookies_for(&victim).is_none());
    }

    #[test]
    fn same_name_on_different_paths_coexists() {
        let mut jar = CookieJar::new();
        let base = Url::parse("https://example.com/").unwrap();
        jar.set_cookies(&base, &["a=1; Path=/one".to_string()]);
        jar.set_cookies(&base, &["a=2; Path=/two".to_string()]);
        assert_eq!(
            jar.cookies_for(&Url::parse("https://example.com/one/x").unwrap()),
            Some("a=1".to_string())
        );
        assert_eq!(
            jar.cookies_for(&Url::parse("https://example.com/two/x").unwrap()),
            Some("a=2".to_string())
        );
    }

    #[test]
    fn default_path_is_the_request_directory() {
        let mut jar = CookieJar::new();
        let page = Url::parse("https://example.com/foo/bar").unwrap();
        jar.set_cookies(&page, &["a=1".to_string()]);
        assert_eq!(
            jar.cookies_for(&Url::parse("https://example.com/foo/baz").unwrap()),
            Some("a=1".to_string())
        );
        assert!(
            jar.cookies_for(&Url::parse("https://example.com/other").unwrap())
                .is_none()
        );
    }

    #[test]
    fn cookie_prefixes_are_enforced() {
        let mut jar = CookieJar::new();
        let origin = Url::parse("http://example.com/").unwrap();
        jar.set_cookies(&origin, &["__Host-a=1; Path=/".to_string()]);
        jar.set_cookies(&origin, &["__Secure-b=1; Secure".to_string()]);
        assert!(jar.cookies_for(&origin).is_none());
    }

    #[test]
    fn cookie_count_is_bounded() {
        let mut jar = CookieJar::new();
        let origin = Url::parse("https://example.com/").unwrap();
        for index in 0..1000 {
            jar.set_cookies(&origin, &[format!("k{index}=v; Path=/p{index}")]);
        }
        assert!(jar.cookie_count() <= MAX_COOKIES_PER_DOMAIN);
    }

    #[test]
    fn path_order_is_longest_first() {
        let mut jar = CookieJar::new();
        let origin = Url::parse("https://example.com/").unwrap();
        jar.set_cookies(&origin, &["root=1; Path=/".to_string()]);
        jar.set_cookies(&origin, &["deep=1; Path=/deep/x".to_string()]);
        jar.set_cookies(&origin, &["shallow=1; Path=/deep".to_string()]);
        assert_eq!(
            jar.cookies_for(&Url::parse("https://example.com/deep/x/y").unwrap()),
            Some("deep=1; shallow=1; root=1".to_string())
        );
    }
}
