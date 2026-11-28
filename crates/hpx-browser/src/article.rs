//! Readability-style article extraction.
//!
//! The high-level [`extract_article`] function is a thin adapter over
//! `dom_smoothie` (the Rust Readability port used by servo-fetch); the
//! markdown conversion reuses the in-tree converter, so this module adds
//! semantics rather than a second HTML pipeline.

use dom_query::{Document, Matcher};
use dom_smoothie::Readability;
use serde::Serialize;

/// Options controlling article extraction.
#[derive(Debug, Clone)]
pub struct ExtractOptions {
    /// Run Readability instead of returning the whole document text.
    pub readability: bool,
    /// Restrict extraction to one CSS selector.
    pub selector: Option<String>,
    /// Include a Markdown rendering in [`Article::text`].
    pub markdown: bool,
    /// Visibility policy applied before Readability.
    pub visibility: crate::visibility::VisibilityPolicy,
}

impl Default for ExtractOptions {
    fn default() -> Self {
        Self {
            readability: true,
            selector: None,
            markdown: true,
            visibility: crate::visibility::VisibilityPolicy::Moderate,
        }
    }
}

/// Structured article output.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct Article {
    /// Document title.
    pub title: String,
    /// Author/byline, when Readability found one.
    pub byline: Option<String>,
    /// Short excerpt/summary, when Readability found one.
    pub excerpt: Option<String>,
    /// Extracted HTML content.
    pub content: String,
    /// Markdown (or plain text when `markdown = false`).
    pub text: String,
    /// Document language.
    pub lang: Option<String>,
    /// Source URL.
    pub url: String,
}

#[derive(Debug, thiserror::Error)]
pub enum ExtractError {
    /// The supplied CSS selector is invalid.
    #[error("invalid CSS selector: {0}")]
    InvalidSelector(String),
    /// Readability failed and no fallback was available.
    #[error("readability failed: {0}")]
    Readability(String),
}

/// Extract readable content from an HTML document.
pub fn extract_article(
    html: &str,
    url: &str,
    options: &ExtractOptions,
) -> Result<Article, ExtractError> {
    let document = Document::from(html);
    strip_boilerplate(&document, options.visibility);

    if let Some(selector) = options.selector.as_deref() {
        let matcher = Matcher::new(selector)
            .map_err(|_| ExtractError::InvalidSelector(selector.to_string()))?;
        let selected = document.select_matcher(&matcher);
        let content = selected.html().to_string();
        let text = if options.markdown {
            crate::markdown::html_to_markdown(&content)
        } else {
            selected.text().to_string()
        };
        return Ok(Article {
            title: document.select("title").text().to_string(),
            byline: None,
            excerpt: None,
            content,
            text,
            lang: document
                .select("html")
                .attr("lang")
                .map(|value| value.to_string()),
            url: url.to_string(),
        });
    }

    if options.readability {
        // Readability requires a base URL for relative links. `data:` and
        // `about:` documents have no web origin; use a local placeholder.
        let readability_url = if url.starts_with("http://") || url.starts_with("https://") {
            url
        } else {
            "http://localhost/"
        };
        let mut readability = Readability::with_document(document, Some(readability_url), None)
            .map_err(|error| ExtractError::Readability(error.to_string()))?;
        let article = readability
            .parse()
            .map_err(|error| ExtractError::Readability(error.to_string()))?;
        let content = article.content.to_string();
        let mut text = if options.markdown {
            crate::markdown::html_to_markdown(&content)
        } else {
            article.text_content.to_string()
        };
        if options.markdown
            && !article.title.trim().is_empty()
            && !text.trim_start().starts_with('#')
        {
            text = format!("# {}\n\n{}", article.title.trim(), text.trim_start());
        }
        return Ok(Article {
            title: article.title.clone(),
            byline: article.byline.clone(),
            excerpt: article.excerpt.clone(),
            content,
            text,
            lang: article.lang.clone(),
            url: url.to_string(),
        });
    }

    document.select("script, style, noscript").remove();
    let content = document.select("body").html().to_string();
    let text = if options.markdown {
        crate::markdown::html_to_markdown(&content)
    } else {
        document.select("body").text().to_string()
    };
    Ok(Article {
        title: document.select("title").text().to_string(),
        byline: None,
        excerpt: None,
        content,
        text,
        lang: document
            .select("html")
            .attr("lang")
            .map(|value| value.to_string()),
        url: url.to_string(),
    })
}

/// Remove obvious boilerplate before Readability sees the document.
fn strip_boilerplate(document: &Document, policy: crate::visibility::VisibilityPolicy) {
    if policy == crate::visibility::VisibilityPolicy::Off {
        document
            .select("script, style, noscript, template")
            .remove();
        return;
    }
    for selector in [
        "script, style, noscript, template",
        "nav, header, footer, aside",
        "[aria-hidden=\"true\"], [hidden]",
        "[role=\"dialog\"][aria-modal=\"true\"]",
        "[class*=\"cookie\"], [id*=\"cookie\"]",
        "[class*=\"consent\"], [id*=\"consent\"]",
        "[class*=\"gdpr\"], [id*=\"gdpr\"]",
        "[style*=\"display:none\"], [style*=\"display: none\"]",
        "[style*=\"opacity:0\"], [style*=\"opacity: 0\"]",
    ] {
        document.select(selector).remove();
    }
    if policy.strips_sr_only() {
        document
            .select(".sr-only, .visually-hidden, .screen-reader-only")
            .remove();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ARTICLE: &str = r#"<!DOCTYPE html>
        <html lang="en"><head><title>A Test Article</title></head><body>
        <nav>NAV-MARKER</nav>
        <article>
          <h1>A Test Article</h1>
          <p class="byline">By Jane Doe</p>
          <p>This is the main article content with enough words to satisfy the
             readability heuristics. It contains several sentences so the
             algorithm can distinguish it from the navigation and footer.</p>
          <p>A second paragraph continues the article with more useful text.</p>
        </article>
        <footer>FOOTER-MARKER</footer>
        </body></html>"#;

    #[test]
    fn readability_extracts_article_and_marks_markdown() {
        let article =
            extract_article(ARTICLE, "https://example.com/a", &ExtractOptions::default()).unwrap();
        assert_eq!(article.title, "A Test Article");
        assert!(article.text.contains("main article content"));
        assert!(article.text.starts_with('#'), "{}", article.text);
    }

    #[test]
    fn selector_limits_extraction_to_a_subtree() {
        let options = ExtractOptions {
            selector: Some("article".to_string()),
            ..Default::default()
        };
        let article = extract_article(ARTICLE, "https://example.com/a", &options).unwrap();
        assert!(article.content.contains("main article content"));
        assert!(!article.content.contains("NAV-MARKER"));
        assert!(!article.content.contains("FOOTER-MARKER"));
    }

    #[test]
    fn invalid_selector_is_reported() {
        let options = ExtractOptions {
            selector: Some("###not-a-selector[[[".to_string()),
            ..Default::default()
        };
        let error = extract_article(ARTICLE, "https://example.com/a", &options).unwrap_err();
        assert!(matches!(error, ExtractError::InvalidSelector(_)));
    }
}
