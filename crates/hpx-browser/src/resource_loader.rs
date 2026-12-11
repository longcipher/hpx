use std::{collections::HashSet, hash::BuildHasher};

use ahash::AHashSet;

use crate::{
    dom::{Dom, NodeId},
    net::RedirectPolicy,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ResourceType {
    Stylesheet,
    Script,
    Image,
    Font,
    Media,
}

impl ResourceType {
    /// Parse a CLI/user-facing resource-type name.
    ///
    /// Accepts case-insensitive names: `stylesheet`/`css`, `script`/`js`,
    /// `image`/`img`, `font`, `media`/`video`/`audio`.
    pub fn from_name(name: &str) -> Option<Self> {
        match name.trim().to_ascii_lowercase().as_str() {
            "stylesheet" | "css" | "style" => Some(Self::Stylesheet),
            "script" | "js" => Some(Self::Script),
            "image" | "img" | "images" => Some(Self::Image),
            "font" | "fonts" => Some(Self::Font),
            "media" | "video" | "audio" => Some(Self::Media),
            _ => None,
        }
    }

    /// Canonical user-facing name.
    pub const fn as_name(self) -> &'static str {
        match self {
            Self::Stylesheet => "stylesheet",
            Self::Script => "script",
            Self::Image => "image",
            Self::Font => "font",
            Self::Media => "media",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResourceUrl {
    pub resource_type: ResourceType,
    pub url: String,
}

fn get_attr<'a>(attrs: &'a [crate::dom::Attribute], name: &str) -> Option<&'a str> {
    attrs
        .iter()
        .find(|a| a.name.local.eq_ignore_ascii_case(name))
        .map(|a| a.value.as_str())
}

fn extract_from_element(dom: &Dom, id: NodeId) -> Option<ResourceUrl> {
    let node = dom.get(id)?;
    let elem = node.as_element()?;
    let tag = elem.name.local.as_str();
    match tag {
        "link" => {
            let rel = get_attr(&elem.attrs, "rel").unwrap_or("");
            let href = get_attr(&elem.attrs, "href")?;
            if rel.eq_ignore_ascii_case("stylesheet") {
                Some(ResourceUrl {
                    resource_type: ResourceType::Stylesheet,
                    url: href.to_owned(),
                })
            } else if rel.eq_ignore_ascii_case("preload") {
                let as_type = get_attr(&elem.attrs, "as").unwrap_or("");
                let rt = if as_type.eq_ignore_ascii_case("font") {
                    ResourceType::Font
                } else if as_type.eq_ignore_ascii_case("style") {
                    ResourceType::Stylesheet
                } else if as_type.eq_ignore_ascii_case("script") {
                    ResourceType::Script
                } else if as_type.eq_ignore_ascii_case("image") {
                    ResourceType::Image
                } else {
                    return None;
                };
                Some(ResourceUrl {
                    resource_type: rt,
                    url: href.to_owned(),
                })
            } else {
                None
            }
        }
        "script" => {
            let src = get_attr(&elem.attrs, "src")?;
            Some(ResourceUrl {
                resource_type: ResourceType::Script,
                url: src.to_owned(),
            })
        }
        "img" => {
            let src = get_attr(&elem.attrs, "src")?;
            Some(ResourceUrl {
                resource_type: ResourceType::Image,
                url: src.to_owned(),
            })
        }
        "video" | "audio" => {
            let src = get_attr(&elem.attrs, "src")?;
            Some(ResourceUrl {
                resource_type: ResourceType::Media,
                url: src.to_owned(),
            })
        }
        _ => None,
    }
}

/// Extract all resource URLs from the DOM.
#[cfg_attr(feature = "hotpath", hotpath::measure)]
pub fn extract_resource_urls(dom: &Dom) -> Vec<ResourceUrl> {
    let mut results = Vec::new();
    let mut seen = AHashSet::new();
    let mut stack = vec![dom.document()];
    let mut visited = AHashSet::new();

    while let Some(id) = stack.pop() {
        if !visited.insert(id) {
            continue;
        }
        if let Some(resource) = extract_from_element(dom, id)
            && seen.insert(resource.url.clone())
        {
            results.push(resource);
        }
        // push children in reverse so we visit in document order
        let children = dom.children(id);
        for child in children.into_iter().rev() {
            stack.push(child);
        }
    }

    results
}

/// A fetched resource with its content and metadata.
#[derive(Debug, Clone)]
pub struct LoadedResource {
    pub url: String,
    pub resource_type: ResourceType,
    pub content: String,
    pub content_type: Option<String>,
}

/// One subresource request as seen by the network layer.
///
/// Mirrors the fields CDP needs for `Network.requestWillBeSent`,
/// `Network.responseReceived`, `Network.loadingFinished` and
/// `Network.loadingFailed`, and keeps the body for `Network.getResponseBody`.
#[derive(Debug, Clone)]
pub struct NetworkResource {
    pub url: String,
    /// CDP `Network.*` resource type string.
    pub request_type: &'static str,
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub mime_type: Option<String>,
    pub body: Vec<u8>,
    pub error: Option<String>,
}

enum FetchOutcome {
    Loaded {
        loaded: LoadedResource,
        network: NetworkResource,
    },
    Failed(NetworkResource),
}

/// Fetch all resources concurrently through the SSRF-guarded
/// [`HttpClient`](crate::net::HttpClient).
///
/// Subresource requests MUST go through the same guarded client as the main
/// document: attacker-controlled HTML can reference internal endpoints
/// (`<img src="http://169.254.169.254/...">`), and fetched scripts are later
/// executed, so bypassing the SSRF check here would expose the host network.
///
/// Respects `block_types` — blocked resources are skipped.
/// Caps concurrent requests at `max_concurrent` (default 6).
/// Individual resource timeout: 5s. Total timeout: 15s.
pub async fn fetch_resources<S: BuildHasher>(
    client: &crate::net::HttpClient,
    urls: Vec<ResourceUrl>,
    block_types: &HashSet<ResourceType, S>,
    max_concurrent: usize,
) -> Vec<LoadedResource> {
    fetch_resources_with_log(client, urls, block_types, max_concurrent)
        .await
        .0
}

/// Like [`fetch_resources`], but also returns the per-request network log.
pub async fn fetch_resources_with_log<S: BuildHasher>(
    client: &crate::net::HttpClient,
    urls: Vec<ResourceUrl>,
    block_types: &HashSet<ResourceType, S>,
    max_concurrent: usize,
) -> (Vec<LoadedResource>, Vec<NetworkResource>) {
    let filtered = filter_by_block_types(urls, block_types);
    if filtered.is_empty() {
        return (Vec::new(), Vec::new());
    }

    let semaphore = std::sync::Arc::new(tokio::sync::Semaphore::new(max_concurrent));

    let total = tokio::time::timeout(std::time::Duration::from_secs(15), async {
        let mut set = tokio::task::JoinSet::new();

        for resource in filtered {
            let sem = semaphore.clone();
            let client = client.clone();
            set.spawn(async move {
                let _permit = match sem.acquire().await {
                    Ok(p) => p,
                    Err(_) => return None,
                };
                let result = tokio::time::timeout(
                    std::time::Duration::from_secs(5),
                    client.request("GET", &resource.url, None, &[], RedirectPolicy::Manual),
                )
                .await;

                match result {
                    Ok(Ok(resp)) => {
                        let content_type = resp.headers.get("content-type").cloned();
                        let content = resp.text();
                        let network = NetworkResource {
                            url: resp.url.clone(),
                            request_type: cdp_request_type(resource.resource_type),
                            status: resp.status,
                            headers: resp
                                .headers
                                .iter()
                                .map(|(name, value)| (name.clone(), value.clone()))
                                .collect(),
                            mime_type: content_type.clone(),
                            body: resp.body,
                            error: None,
                        };
                        let loaded = LoadedResource {
                            url: resp.url,
                            resource_type: resource.resource_type,
                            content,
                            content_type,
                        };
                        Some(FetchOutcome::Loaded { loaded, network })
                    }
                    Ok(Err(error)) => Some(FetchOutcome::Failed(NetworkResource {
                        url: resource.url,
                        request_type: cdp_request_type(resource.resource_type),
                        status: 0,
                        headers: Vec::new(),
                        mime_type: None,
                        body: Vec::new(),
                        error: Some(error.to_string()),
                    })),
                    Err(_) => Some(FetchOutcome::Failed(NetworkResource {
                        url: resource.url,
                        request_type: cdp_request_type(resource.resource_type),
                        status: 0,
                        headers: Vec::new(),
                        mime_type: None,
                        body: Vec::new(),
                        error: Some("request timed out".to_string()),
                    })),
                }
            });
        }

        let mut resources = Vec::new();
        let mut log = Vec::new();
        while let Some(res) = set.join_next().await {
            match res {
                Ok(Some(FetchOutcome::Loaded { loaded, network })) => {
                    resources.push(loaded);
                    log.push(network);
                }
                Ok(Some(FetchOutcome::Failed(network))) => log.push(network),
                _ => {}
            }
        }
        (resources, log)
    })
    .await;

    total.unwrap_or_default()
}

/// CDP `Network.*` resource type for a fetched resource.
#[must_use]
pub fn cdp_request_type(resource_type: ResourceType) -> &'static str {
    match resource_type {
        ResourceType::Stylesheet => "Stylesheet",
        ResourceType::Script => "Script",
        ResourceType::Image => "Image",
        ResourceType::Font => "Font",
        ResourceType::Media => "Media",
    }
}

/// Filter resources by blocked types.
pub fn filter_by_block_types<S: BuildHasher>(
    resources: Vec<ResourceUrl>,
    block_types: &HashSet<ResourceType, S>,
) -> Vec<ResourceUrl> {
    resources
        .into_iter()
        .filter(|r| !block_types.contains(&r.resource_type))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::html_parser::parse_html;

    #[test]
    fn resource_type_from_name() {
        assert_eq!(ResourceType::from_name("image"), Some(ResourceType::Image));
        assert_eq!(ResourceType::from_name("IMG"), Some(ResourceType::Image));
        assert_eq!(
            ResourceType::from_name("css"),
            Some(ResourceType::Stylesheet)
        );
        assert_eq!(ResourceType::from_name("js"), Some(ResourceType::Script));
        assert_eq!(ResourceType::from_name("font"), Some(ResourceType::Font));
        assert_eq!(ResourceType::from_name("media"), Some(ResourceType::Media));
        assert_eq!(ResourceType::from_name("nope"), None);
    }

    #[test]
    fn resource_type_as_name_roundtrip() {
        for rt in [
            ResourceType::Stylesheet,
            ResourceType::Script,
            ResourceType::Image,
            ResourceType::Font,
            ResourceType::Media,
        ] {
            assert_eq!(ResourceType::from_name(rt.as_name()), Some(rt));
        }
    }

    #[test]
    fn extract_stylesheet() {
        let dom = parse_html(
            r#"<html><head><link rel="stylesheet" href="/style.css"></head><body></body></html>"#,
        );
        let urls = extract_resource_urls(&dom);
        assert_eq!(urls.len(), 1);
        assert_eq!(urls[0].resource_type, ResourceType::Stylesheet);
        assert_eq!(urls[0].url, "/style.css");
    }

    #[test]
    fn extract_script() {
        let dom =
            parse_html(r#"<html><head><script src="/app.js"></script></head><body></body></html>"#);
        let urls = extract_resource_urls(&dom);
        assert_eq!(urls.len(), 1);
        assert_eq!(urls[0].resource_type, ResourceType::Script);
        assert_eq!(urls[0].url, "/app.js");
    }

    #[test]
    fn extract_img() {
        let dom = parse_html(r#"<html><body><img src="/logo.png"></body></html>"#);
        let urls = extract_resource_urls(&dom);
        assert_eq!(urls.len(), 1);
        assert_eq!(urls[0].resource_type, ResourceType::Image);
        assert_eq!(urls[0].url, "/logo.png");
    }

    #[test]
    fn extract_video_and_audio() {
        let dom = parse_html(
            r#"<html><body><video src="/v.mp4"></video><audio src="/a.mp3"></audio></body></html>"#,
        );
        let urls = extract_resource_urls(&dom);
        assert_eq!(urls.len(), 2);
        assert!(urls.iter().all(|r| r.resource_type == ResourceType::Media));
    }

    #[test]
    fn extract_preload_font() {
        let dom = parse_html(
            r#"<html><head><link rel="preload" href="/font.woff2" as="font" crossorigin></head><body></body></html>"#,
        );
        let urls = extract_resource_urls(&dom);
        assert_eq!(urls.len(), 1);
        assert_eq!(urls[0].resource_type, ResourceType::Font);
        assert_eq!(urls[0].url, "/font.woff2");
    }

    #[test]
    fn inline_script_ignored() {
        let dom = parse_html(r#"<html><head><script>alert(1)</script></head><body></body></html>"#);
        let urls = extract_resource_urls(&dom);
        assert!(urls.is_empty());
    }

    #[test]
    fn all_resource_types() {
        let dom = parse_html(
            r#"<html>
            <head>
                <link rel="stylesheet" href="/style.css">
                <script src="/app.js"></script>
                <link rel="preload" href="/font.woff2" as="font">
            </head>
            <body>
                <img src="/photo.jpg">
                <video src="/clip.mp4"></video>
            </body>
            </html>"#,
        );
        let urls = extract_resource_urls(&dom);
        assert_eq!(urls.len(), 5);
        let types: HashSet<ResourceType> = urls.iter().map(|r| r.resource_type).collect();
        assert!(types.contains(&ResourceType::Stylesheet));
        assert!(types.contains(&ResourceType::Script));
        assert!(types.contains(&ResourceType::Image));
        assert!(types.contains(&ResourceType::Font));
        assert!(types.contains(&ResourceType::Media));
    }

    #[test]
    fn dedup_same_url() {
        let dom = parse_html(
            r#"<html><head>
                <link rel="stylesheet" href="/style.css">
                <link rel="stylesheet" href="/style.css">
            </head><body></body></html>"#,
        );
        let urls = extract_resource_urls(&dom);
        assert_eq!(urls.len(), 1);
    }

    #[test]
    fn filter_blocks_stylesheets() {
        let dom = parse_html(
            r#"<html><head>
                <link rel="stylesheet" href="/style.css">
                <script src="/app.js"></script>
            </head><body><img src="/logo.png"></body></html>"#,
        );
        let urls = extract_resource_urls(&dom);
        let mut block = HashSet::new();
        block.insert(ResourceType::Stylesheet);
        let filtered = filter_by_block_types(urls, &block);
        assert_eq!(filtered.len(), 2);
        assert!(
            filtered
                .iter()
                .all(|r| r.resource_type != ResourceType::Stylesheet)
        );
    }

    #[test]
    fn filter_empty_block_returns_all() {
        let dom = parse_html(
            r#"<html><head><link rel="stylesheet" href="/s.css"></head><body><img src="/i.png"></body></html>"#,
        );
        let urls = extract_resource_urls(&dom);
        let block = HashSet::new();
        let filtered = filter_by_block_types(urls.clone(), &block);
        assert_eq!(filtered.len(), urls.len());
    }

    #[test]
    fn filter_all_blocks_returns_empty() {
        let dom = parse_html(
            r#"<html><head>
                <link rel="stylesheet" href="/style.css">
                <script src="/app.js"></script>
            </head><body><img src="/logo.png"></body></html>"#,
        );
        let urls = extract_resource_urls(&dom);
        let mut block = HashSet::new();
        block.insert(ResourceType::Stylesheet);
        block.insert(ResourceType::Script);
        block.insert(ResourceType::Image);
        block.insert(ResourceType::Font);
        block.insert(ResourceType::Media);
        let filtered = filter_by_block_types(urls, &block);
        assert!(filtered.is_empty());
    }

    #[test]
    fn filter_idempotent() {
        let dom = parse_html(
            r#"<html><head>
                <link rel="stylesheet" href="/style.css">
                <script src="/app.js"></script>
            </head><body><img src="/logo.png"></body></html>"#,
        );
        let urls = extract_resource_urls(&dom);
        let mut block = HashSet::new();
        block.insert(ResourceType::Stylesheet);
        let once = filter_by_block_types(urls.clone(), &block);
        let twice = filter_by_block_types(once.clone(), &block);
        assert_eq!(once, twice);
    }

    #[test]
    fn block_images_from_html() {
        let dom =
            parse_html(r#"<html><body><img src="/photo.jpg"><img src="/icon.png"></body></html>"#);
        let urls = extract_resource_urls(&dom);
        assert_eq!(urls.len(), 2);
        assert!(urls.iter().all(|r| r.resource_type == ResourceType::Image));
        let mut block = HashSet::new();
        block.insert(ResourceType::Image);
        let filtered = filter_by_block_types(urls, &block);
        assert!(filtered.is_empty());
    }

    #[test]
    fn no_resources() {
        let dom = parse_html(r#"<html><body><p>Hello</p></body></html>"#);
        let urls = extract_resource_urls(&dom);
        assert!(urls.is_empty());
    }

    /// Serve `routes` (path -> (content-type, body)) over HTTP/1.1, one
    /// connection at a time. Each accepted connection keeps reading requests
    /// until the client closes it, because the hpx client pools and reuses
    /// keep-alive connections for concurrent requests to the same host. The
    /// accept loop stops once all routes have been served or `timeout` elapses,
    /// then drains the connection handlers, so the task never hangs even if
    /// requests fail.
    async fn serve_resources(
        listener: tokio::net::TcpListener,
        routes: std::collections::HashMap<String, (String, String)>,
        timeout: std::time::Duration,
    ) {
        use std::sync::atomic::{AtomicUsize, Ordering};

        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let served = std::sync::Arc::new(AtomicUsize::new(0));
        let total = routes.len();
        let served_total = total;
        let deadline = tokio::time::Instant::now() + timeout;
        let mut handles = tokio::task::JoinSet::new();

        // Completes once every route has been served; polled alongside `accept`
        // so the loop stops as soon as the requests are done instead of waiting
        // for `deadline` while blocked on `accept`.
        let all_served = {
            let served = served.clone();
            async move {
                while served.load(Ordering::Relaxed) < total {
                    tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                }
            }
        };
        tokio::pin!(all_served);

        loop {
            tokio::select! {
                _ = &mut all_served => break,
                _ = tokio::time::sleep_until(deadline) => break,
                accepted = listener.accept() => {
                    let Ok((mut stream, _)) = accepted else { break };
                    let routes = routes.clone();
                    let served = served.clone();
                    let total = served_total;
                    handles.spawn(async move {
                        let mut buf = [0u8; 2048];
                        loop {
                            // Read one request head (headers end at CRLFCRLF);
                            // EOF means the client closed the pooled connection.
                            let mut head = Vec::new();
                            let mut got_request = false;
                            loop {
                                match stream.read(&mut buf).await {
                                    Ok(0) | Err(_) => {
                                        break;
                                    }
                                    Ok(n) => {
                                        head.extend_from_slice(&buf[..n]);
                                        if head.windows(4).any(|w| w == b"\r\n\r\n")
                                            || head.len() > 64 * 1024
                                        {
                                            got_request = true;
                                            break;
                                        }
                                    }
                                }
                            }
                            if !got_request {
                                break;
                            }
                            let path = head
                                .split(|&b| b == b' ')
                                .nth(1)
                                .and_then(|p| std::str::from_utf8(p).ok())
                                .unwrap_or("/");
                            let response = match routes.get(path) {
                                Some((ct, body)) => format!(
                                    "HTTP/1.1 200 OK\r\nContent-Type: {ct}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                                    body.len()
                                ),
                                None => {
                                    "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                                        .to_string()
                                }
                            };
                            if stream.write_all(response.as_bytes()).await.is_err() {
                                break;
                            }
                            served.fetch_add(1, Ordering::Relaxed);
                            // `Connection: close` makes the client close
                            // the connection after this response, so the
                            // next `read` returns EOF and this handler
                            // exits without waiting for the client's
                            // pooled-connection idle timeout.
                            if served.load(Ordering::Relaxed) >= total {
                                let _ = stream.shutdown().await;
                                break;
                            }
                        }
                    });
                }
            }
        }
        while handles.join_next().await.is_some() {}
    }

    #[tokio::test]
    async fn fetch_resources_concurrent() {
        use std::collections::HashMap;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let base = format!("http://{addr}");

        let routes: HashMap<String, (String, String)> = [
            (
                "/style.css".to_string(),
                ("text/css".to_string(), "body{}".to_string()),
            ),
            (
                "/app.js".to_string(),
                ("application/javascript".to_string(), "alert(1)".to_string()),
            ),
            (
                "/logo.png".to_string(),
                ("image/png".to_string(), "PNGDATA".to_string()),
            ),
        ]
        .into_iter()
        .collect();

        let server = tokio::spawn(serve_resources(
            listener,
            routes.clone(),
            std::time::Duration::from_secs(10),
        ));

        let urls: Vec<ResourceUrl> = routes
            .keys()
            .map(|path| ResourceUrl {
                resource_type: if path.ends_with(".css") {
                    ResourceType::Stylesheet
                } else if path.ends_with(".js") {
                    ResourceType::Script
                } else {
                    ResourceType::Image
                },
                url: format!("{base}{path}"),
            })
            .collect();

        let client = crate::net::HttpClient::new(hpx::BrowserProfile::Chrome)
            .unwrap()
            .allow_private_network(true);
        let loaded = fetch_resources(&client, urls, &HashSet::new(), 6).await;
        server.await.unwrap();

        assert_eq!(loaded.len(), 3);
        let mut contents: Vec<&str> = loaded.iter().map(|r| r.content.as_str()).collect();
        contents.sort_unstable();
        assert_eq!(contents, vec!["PNGDATA", "alert(1)", "body{}"]);
    }

    #[tokio::test]
    async fn fetch_resources_respects_block_types() {
        use tokio::io::AsyncWriteExt;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let base = format!("http://{addr}");

        let _server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let body = "body{}";
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/css\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            );
            stream.write_all(response.as_bytes()).await.unwrap();
        });

        let urls = vec![ResourceUrl {
            resource_type: ResourceType::Stylesheet,
            url: format!("{base}/style.css"),
        }];

        let mut block = HashSet::new();
        block.insert(ResourceType::Stylesheet);
        let client = crate::net::HttpClient::new(hpx::BrowserProfile::Chrome)
            .unwrap()
            .allow_private_network(true);
        let loaded = fetch_resources(&client, urls, &block, 6).await;

        assert!(loaded.is_empty());
        // server never got a connection since it was blocked
    }

    #[tokio::test]
    async fn fetch_resources_empty_input() {
        let client = crate::net::HttpClient::new(hpx::BrowserProfile::Chrome)
            .unwrap()
            .allow_private_network(true);
        let loaded = fetch_resources(&client, vec![], &HashSet::new(), 6).await;
        assert!(loaded.is_empty());
    }
}

#[cfg(test)]
#[cfg(feature = "proptest")]
mod proptests {
    use proptest::prelude::*;

    use super::*;
    use crate::html_parser::parse_html;

    fn url_strategy() -> impl Strategy<Value = String> {
        // First char is always a letter to avoid protocol-relative URLs ("//")
        // that cause blitz-dom to panic during URL resolution.
        ("[a-zA-Z]", prop::collection::vec("[a-zA-Z0-9/._-]", 0..19))
            .prop_map(|(first, rest)| format!("{}{}", first, rest.join("")))
    }

    fn resource_tag_strategy() -> impl Strategy<Value = String> {
        prop_oneof![
            // link stylesheet
            url_strategy().prop_map(|href| format!(r#"<link rel="stylesheet" href="{}">"#, href)),
            // script src
            url_strategy().prop_map(|src| format!(r#"<script src="{}"></script>"#, src)),
            // img src
            url_strategy().prop_map(|src| format!(r#"<img src="{}">"#, src)),
            // video src
            url_strategy().prop_map(|src| format!(r#"<video src="{}"></video>"#, src)),
            // audio src
            url_strategy().prop_map(|src| format!(r#"<audio src="{}"></audio>"#, src)),
        ]
    }

    fn html_with_resources_strategy() -> impl Strategy<Value = String> {
        prop::collection::vec(resource_tag_strategy(), 0..10).prop_map(|tags| {
            format!(
                r#"<html><head>{}</head><body>{}</body></html>"#,
                tags[..tags.len().min(tags.len() / 2)].join(""),
                tags[tags.len().min(tags.len() / 2)..].join("")
            )
        })
    }

    proptest! {
        #[test]
        fn extracted_urls_are_nonempty_strings(html in html_with_resources_strategy()) {
            let dom = parse_html(&html);
            let urls = extract_resource_urls(&dom);
            for r in &urls {
                prop_assert!(!r.url.is_empty());
            }
        }

        #[test]
        fn block_filtering_removes_blocked_types(html in html_with_resources_strategy()) {
            let dom = parse_html(&html);
            let urls = extract_resource_urls(&dom);
            let mut block = HashSet::new();
            block.insert(ResourceType::Stylesheet);
            let filtered = filter_by_block_types(urls, &block);
            for r in &filtered {
                prop_assert_ne!(r.resource_type, ResourceType::Stylesheet);
            }
        }

        #[test]
        fn block_filtering_is_idempotent(html in html_with_resources_strategy()) {
            let dom = parse_html(&html);
            let urls = extract_resource_urls(&dom);
            let mut block = HashSet::new();
            block.insert(ResourceType::Script);
            let once = filter_by_block_types(urls.clone(), &block);
            let twice = filter_by_block_types(once.clone(), &block);
            prop_assert_eq!(once, twice);
        }
    }
}
