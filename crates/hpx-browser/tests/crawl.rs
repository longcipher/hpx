//! Crawler integration test over a local site.

#![allow(
    clippy::allow_attributes,
    clippy::expect_used,
    clippy::unwrap_used,
    missing_docs,
    unfulfilled_lint_expectations
)]

use axum::{Router, response::Html, routing::get};
use hpx_browser::crawl::{CrawlOptions, crawl};

async fn site() -> String {
    let app = Router::new()
        .route(
            "/",
            get(|| async {
                Html("<html><body><a href='/a'>A</a> <a href='/b'>B</a></body></html>")
            }),
        )
        .route(
            "/a",
            get(|| async { Html("<html><body><h1>A</h1><a href='/'>home</a></body></html>") }),
        )
        .route(
            "/b",
            get(|| async { Html("<html><body><h1>B</h1></body></html>") }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    format!("http://{addr}/")
}

#[tokio::test]
async fn crawls_same_origin_links_breadth_first() {
    let url = site().await;
    let pages = crawl(
        &url,
        &CrawlOptions {
            max_pages: 5,
            max_depth: 1,
            same_origin: true,
            obey_robots: false,
        },
    )
    .await
    .unwrap();

    let urls = pages
        .iter()
        .map(|page| page.url.as_str())
        .collect::<Vec<_>>();
    assert!(urls.contains(&url.as_str()), "{urls:?}");
    assert!(urls.iter().any(|page| page.ends_with("/a")), "{urls:?}");
    assert!(urls.iter().any(|page| page.ends_with("/b")), "{urls:?}");
    assert!(pages.iter().any(|page| page.markdown.contains('A')));
}
