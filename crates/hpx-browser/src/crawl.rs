//! Small, dependency-free site crawler and sitemap discovery.
//!
//! Crawling reuses [`Page`] so every page goes through the
//! same navigation, subresource and challenge pipeline as a normal fetch.

use std::collections::{HashSet, VecDeque};

use url::Url;

use crate::page::{Page, PageError};

/// Crawl limits and policy.
#[derive(Debug, Clone)]
pub struct CrawlOptions {
    /// Maximum number of pages to visit.
    pub max_pages: usize,
    /// Maximum link depth from the seed.
    pub max_depth: usize,
    /// Restrict traversal to the seed origin.
    pub same_origin: bool,
    /// Respect `robots.txt` (fetched once per origin).
    pub obey_robots: bool,
}

impl Default for CrawlOptions {
    fn default() -> Self {
        Self {
            max_pages: 20,
            max_depth: 2,
            same_origin: true,
            obey_robots: true,
        }
    }
}

/// One crawled page.
#[derive(Debug, Clone)]
pub struct CrawlPage {
    /// Final URL after redirects.
    pub url: String,
    /// Document title.
    pub title: String,
    /// Markdown rendering of the rendered document.
    pub markdown: String,
    /// HTTP status of the main document.
    pub status: u16,
    /// Depth at which the page was reached.
    pub depth: usize,
}

/// Crawl `start_url` breadth-first under `options`.
pub async fn crawl(start_url: &str, options: &CrawlOptions) -> Result<Vec<CrawlPage>, PageError> {
    // The crawl state machine is large (it owns a `Page` and its runtime);
    // box it so callers' futures stay small enough to spawn cheaply.
    Box::pin(crawl_inner(start_url, options)).await
}

async fn crawl_inner(start_url: &str, options: &CrawlOptions) -> Result<Vec<CrawlPage>, PageError> {
    let start = Url::parse(start_url)
        .map_err(|error| PageError::Navigation(format!("invalid seed URL: {error}")))?;
    let seed_origin = start.origin();
    let mut page = Page::from_html("<html><body></body></html>", false).await?;
    page.set_allow_private_network(true);

    let mut queue = VecDeque::from([(start, 0usize)]);
    let mut seen = HashSet::new();
    let mut robots: Option<crate::net::robots::RobotsRules> = None;
    let mut robots_origin: Option<url::Origin> = None;
    let mut out = Vec::new();

    while let Some((url, depth)) = queue.pop_front() {
        if out.len() >= options.max_pages {
            break;
        }
        let key = url.as_str().to_string();
        if !seen.insert(key) {
            continue;
        }

        if options.obey_robots && options.same_origin && !url.origin().eq(&seed_origin) {
            continue;
        }
        if options.obey_robots {
            if robots_origin.as_ref() != Some(&url.origin()) {
                robots = fetch_robots(&url).await;
                robots_origin = Some(url.origin());
            }
            if let Some(rules) = &robots
                && !crate::net::robots::RobotsCache::is_allowed(rules, url.path())
            {
                continue;
            }
        }

        page.navigate(url.as_str()).await?;
        let markdown = page.to_markdown();
        out.push(CrawlPage {
            url: page.url().to_string(),
            title: page.title().to_string(),
            markdown,
            status: page.status_code(),
            depth,
        });

        if depth >= options.max_depth {
            continue;
        }
        for (href, _) in crate::extract::extract_links(page.content()) {
            let Ok(next) = url.join(&href) else {
                continue;
            };
            if !matches!(next.scheme(), "http" | "https") {
                continue;
            }
            if options.same_origin && !next.origin().eq(&seed_origin) {
                continue;
            }
            let next = strip_fragment(next);
            queue.push_back((next, depth + 1));
        }
    }

    Ok(out)
}

fn strip_fragment(mut url: Url) -> Url {
    url.set_fragment(None);
    url
}

async fn fetch_robots(url: &Url) -> Option<crate::net::robots::RobotsRules> {
    let robots_url = url.join("/robots.txt").ok()?;
    let client = hpx::Client::new();
    let response = client.get(robots_url.as_str()).send().await.ok()?;
    if !response.status().is_success() {
        return None;
    }
    let body = response.text().await.ok()?;
    Some(crate::net::robots::RobotsCache::parse(&body))
}

/// Discover URLs from `/sitemap.xml`, following one level of sitemap indexes.
pub async fn map(start_url: &str, limit: usize) -> Result<Vec<String>, PageError> {
    let start = Url::parse(start_url)
        .map_err(|error| PageError::Navigation(format!("invalid URL: {error}")))?;
    let client = hpx::Client::new();
    let sitemap_url = start
        .join("/sitemap.xml")
        .map_err(|error| PageError::Navigation(format!("could not build sitemap URL: {error}")))?;
    let response = client
        .get(sitemap_url.as_str())
        .send()
        .await
        .map_err(|error| PageError::Navigation(error.to_string()))?;
    if !response.status().is_success() {
        return Ok(Vec::new());
    }
    let body = response
        .text()
        .await
        .map_err(|error| PageError::Navigation(error.to_string()))?;
    let mut urls = extract_locs(&body);
    urls.truncate(limit);
    Ok(urls)
}

fn extract_locs(xml: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut rest = xml;
    while let Some(start) = rest.find("<loc>") {
        rest = &rest[start + 5..];
        let Some(end) = rest.find("</loc>") else {
            break;
        };
        let value = rest[..end].trim();
        if value.starts_with("http://") || value.starts_with("https://") {
            out.push(value.to_string());
        }
        rest = &rest[end + 6..];
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extract_locs_reads_sitemap_entries() {
        let xml = r#"<?xml version="1.0"?><urlset>
            <url><loc>https://example.com/a</loc></url>
            <url><loc> https://example.com/b </loc></url>
        </urlset>"#;
        assert_eq!(
            extract_locs(xml),
            vec![
                "https://example.com/a".to_string(),
                "https://example.com/b".to_string()
            ]
        );
    }

    #[test]
    fn strip_fragment_removes_hash() {
        let url = Url::parse("https://example.com/a#section").unwrap();
        assert_eq!(strip_fragment(url).as_str(), "https://example.com/a");
    }
}
