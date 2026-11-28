//! Extraction-quality regression tests: word-F1 plus `with[]`/`without[]`
//! marker coverage, following servo-fetch's benchmark methodology but run as
//! a fast offline Rust test.

#![cfg(feature = "extract")]
#![allow(
    clippy::allow_attributes,
    clippy::expect_used,
    clippy::unwrap_used,
    missing_docs,
    unfulfilled_lint_expectations
)]

use hpx_browser::{article::ExtractOptions, page::Page};

fn word_f1(predicted: &str, reference: &str) -> f64 {
    let normalize = |text: &str| {
        text.to_lowercase()
            .split(|ch: char| !ch.is_alphanumeric())
            .filter(|token| !token.is_empty())
            .map(ToString::to_string)
            .collect::<Vec<_>>()
    };
    let predicted = normalize(predicted);
    let reference = normalize(reference);
    if predicted.is_empty() || reference.is_empty() {
        return 0.0;
    }
    let mut matched = 0usize;
    let mut used = vec![false; reference.len()];
    for token in &predicted {
        if let Some(index) = reference
            .iter()
            .enumerate()
            .position(|(index, candidate)| !used[index] && candidate == token)
        {
            used[index] = true;
            matched += 1;
        }
    }
    let precision = matched as f64 / predicted.len() as f64;
    let recall = matched as f64 / reference.len() as f64;
    if precision + recall == 0.0 {
        0.0
    } else {
        2.0 * precision * recall / (precision + recall)
    }
}

const ARTICLE: &str = r#"<!DOCTYPE html>
<html lang="en"><head><title>Reliable Extraction</title></head><body>
<nav>NAV-MARKER</nav>
<header role="banner">BANNER-MARKER</header>
<main><article>
  <h1>Reliable Extraction</h1>
  <p class="byline">By Jane Doe</p>
  <p>The extraction pipeline keeps the main article content and removes navigation,
     cookie banners, modal dialogs, and footer boilerplate before an agent sees it.</p>
  <p>A second paragraph adds enough words for readability heuristics to select this
     article as the primary content of the page.</p>
  <p style="display:none">DISPLAY-NONE-MARKER</p>
  <p aria-hidden="true">ARIA-HIDDEN-MARKER</p>
  <div class="cookie-consent">COOKIE-MARKER</div>
  <div role="dialog" aria-modal="true">MODAL-MARKER</div>
</article></main>
<footer>FOOTER-MARKER</footer>
</body></html>"#;

#[tokio::test]
async fn article_quality_keeps_content_and_drops_boilerplate() {
    let page = Page::from_html(ARTICLE, false).await.unwrap();
    let article = page.extract_article(&ExtractOptions::default()).unwrap();

    assert_eq!(article.title, "Reliable Extraction");
    for marker in [
        "The extraction pipeline keeps the main article content",
        "A second paragraph adds enough words",
    ] {
        assert!(
            article.text.contains(marker),
            "{marker} missing:\n{}",
            article.text
        );
    }
    for marker in [
        "NAV-MARKER",
        "BANNER-MARKER",
        "FOOTER-MARKER",
        "DISPLAY-NONE-MARKER",
        "ARIA-HIDDEN-MARKER",
        "COOKIE-MARKER",
        "MODAL-MARKER",
    ] {
        assert!(
            !article.text.contains(marker),
            "{marker} leaked:\n{}",
            article.text
        );
    }

    let reference = "The extraction pipeline keeps the main article content and removes \
        navigation cookie banners modal dialogs and footer boilerplate before an agent sees it \
        A second paragraph adds enough words for readability heuristics to select this article \
        as the primary content of the page";
    let f1 = word_f1(&article.text, reference);
    assert!(f1 >= 0.70, "word-F1 too low: {f1:.3}\n{}", article.text);
}

#[tokio::test]
async fn selector_extraction_is_scoped() {
    let page = Page::from_html(ARTICLE, false).await.unwrap();
    let article = page
        .extract_article(&ExtractOptions {
            selector: Some("article".to_string()),
            ..Default::default()
        })
        .unwrap();
    assert!(article.text.contains("main article content"));
    assert!(!article.text.contains("NAV-MARKER"));
    assert!(!article.text.contains("FOOTER-MARKER"));
}

#[tokio::test]
async fn cjk_content_is_not_dropped() {
    let html = r#"<html lang="zh"><head><title>测试文章</title></head><body>
        <nav>导航</nav>
        <article><h1>测试文章</h1>
        <p>这是文章的主要内容，包含足够多的中文文字，用来验证提取器不会把中文正文丢掉。</p>
        <p>第二段继续提供有效信息，确保正文密度足够。</p></article>
        <footer>页脚</footer>
    </body></html>"#;
    let page = Page::from_html(html, false).await.unwrap();
    let article = page.extract_article(&ExtractOptions::default()).unwrap();
    assert!(article.text.contains("主要内容"), "{}", article.text);
    assert!(!article.text.contains("导航"), "{}", article.text);
    assert!(!article.text.contains("页脚"), "{}", article.text);
}
