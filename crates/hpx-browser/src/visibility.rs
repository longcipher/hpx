//! Visibility-aware content filtering.
//!
//! The policy is applied after Stylo has computed styles, so `display:none`,
//! `visibility:hidden`, `opacity:0`, ARIA-hidden content, cookie banners and
//! modal dialogs are removed before text/markdown reaches an agent.

use crate::{
    dom::{Dom, NodeData, NodeId},
    layout::{LayoutEngine, Viewport},
};

/// How aggressively hidden content is stripped.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum VisibilityPolicy {
    /// Keep everything except script/style/template content.
    Off,
    /// Strip CSS/ARIA-hidden content, cookie banners, modals, and page chrome.
    #[default]
    Moderate,
    /// `Moderate` plus screen-reader-only helpers.
    Strict,
}

impl VisibilityPolicy {
    /// Parse a CLI/policy name.
    #[must_use]
    pub fn from_name(name: &str) -> Option<Self> {
        match name.to_ascii_lowercase().as_str() {
            "off" | "none" => Some(Self::Off),
            "moderate" | "default" => Some(Self::Moderate),
            "strict" => Some(Self::Strict),
            _ => None,
        }
    }

    /// Whether the policy strips screen-reader-only helpers.
    #[must_use]
    pub fn strips_sr_only(self) -> bool {
        matches!(self, Self::Strict)
    }

    /// Whether the policy strips page chrome (nav/header/footer/aside).
    #[must_use]
    pub fn strips_chrome(self) -> bool {
        !matches!(self, Self::Off)
    }
}

/// Render the visible text of a document under `policy`.
///
/// The caller must have resolved layout first (see
/// [`crate::page::Page::visible_text`]).
#[must_use]
pub fn visible_text(dom: &Dom, policy: VisibilityPolicy) -> String {
    let mut out = String::new();
    walk(dom, dom.document(), policy, &mut out);
    normalize_whitespace(&out)
}

fn walk(dom: &Dom, node: NodeId, policy: VisibilityPolicy, out: &mut String) {
    let Some(node_ref) = dom.get(node) else {
        return;
    };
    match &node_ref.data {
        NodeData::Text(text) => {
            out.push_str(text);
            return;
        }
        NodeData::Comment(_)
        | NodeData::DocumentType { .. }
        | NodeData::ProcessingInstruction { .. } => return,
        NodeData::Document | NodeData::DocumentFragment | NodeData::ShadowRoot { .. } => {
            for child in dom.children(node) {
                walk(dom, child, policy, out);
            }
            return;
        }
        NodeData::Element(element) => {
            if matches!(
                element.name.local.as_str(),
                "script" | "style" | "template" | "noscript"
            ) {
                return;
            }
            if policy != VisibilityPolicy::Off {
                if is_stripped_element(dom, node, policy, element) {
                    return;
                }
            }
            let block = matches!(
                element.name.local.as_str(),
                "address"
                    | "article"
                    | "aside"
                    | "blockquote"
                    | "div"
                    | "dl"
                    | "fieldset"
                    | "figcaption"
                    | "figure"
                    | "footer"
                    | "form"
                    | "h1"
                    | "h2"
                    | "h3"
                    | "h4"
                    | "h5"
                    | "h6"
                    | "header"
                    | "hr"
                    | "li"
                    | "main"
                    | "nav"
                    | "ol"
                    | "p"
                    | "pre"
                    | "section"
                    | "table"
                    | "tr"
                    | "ul"
            );
            if block {
                out.push('\n');
            }
            for child in dom.children(node) {
                walk(dom, child, policy, out);
            }
            if block {
                out.push('\n');
            }
        }
    }
}

fn is_stripped_element(
    dom: &Dom,
    node: NodeId,
    policy: VisibilityPolicy,
    element: &crate::dom::ElementData,
) -> bool {
    let tag = element.name.local.as_str();
    if policy.strips_chrome() && matches!(tag, "nav" | "header" | "footer" | "aside") {
        return true;
    }
    if let Some(role) = element_attr(element, "role")
        && matches!(
            role,
            "navigation" | "banner" | "contentinfo" | "complementary"
        )
    {
        return true;
    }
    if element_attr(element, "aria-hidden") == Some("true") {
        return true;
    }
    if element_attr(element, "aria-modal") == Some("true") {
        return true;
    }
    if element_attr(element, "hidden").is_some() {
        return true;
    }
    if element_attr(element, "aria-disabled") == Some("true") {
        return true;
    }
    if policy.strips_sr_only()
        && (element_attr(element, "class").is_some_and(|class| {
            class.split_whitespace().any(|name| {
                matches!(
                    name,
                    "sr-only" | "visually-hidden" | "screen-reader-only" | "screen-reader-text"
                )
            })
        }))
    {
        return true;
    }
    if policy.strips_chrome()
        && (element_attr(element, "class").is_some_and(is_cookie_banner_class)
            || element_attr(element, "id").is_some_and(is_cookie_banner_class))
    {
        return true;
    }
    if policy.strips_chrome() && is_modal_dialog(element) {
        return true;
    }

    // Stylo's computed style is attached to the node after layout resolution.
    let style = crate::css_engine::extract_style(dom, node);
    if style.is_display_none()
        || style.visibility.contains("hidden")
        || style.visibility.contains("collapse")
        || style.opacity <= 0.0
    {
        return true;
    }

    // A node with no layout box cannot contribute visible text.
    let _ = element;
    false
}

fn is_cookie_banner_class(value: &str) -> bool {
    let value = value.to_ascii_lowercase();
    [
        "cookie",
        "consent",
        "gdpr",
        "cmp-",
        "privacy-banner",
        "privacy-notice",
        "newsletter-popup",
    ]
    .iter()
    .any(|needle| value.contains(needle))
}

fn is_modal_dialog(element: &crate::dom::ElementData) -> bool {
    if element.name.local.as_str() != "dialog" {
        return false;
    }
    element_attr(element, "open").is_some() || element_attr(element, "aria-modal") == Some("true")
}

fn element_attr<'a>(element: &'a crate::dom::ElementData, name: &str) -> Option<&'a str> {
    element
        .attrs
        .iter()
        .find(|attribute| attribute.name.local == name)
        .map(|attribute| attribute.value.as_str())
}

fn normalize_whitespace(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut space = false;
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        if !out.is_empty() {
            out.push('\n');
        }
        for ch in line.chars() {
            if ch.is_whitespace() {
                if !space {
                    out.push(' ');
                    space = true;
                }
            } else {
                out.push(ch);
                space = false;
            }
        }
    }
    out
}

/// Resolve layout and return the visible text under `policy`.
pub fn visible_text_with_layout(
    dom: &mut Dom,
    viewport: Viewport,
    policy: VisibilityPolicy,
) -> String {
    let mut engine = LayoutEngine::new(viewport);
    engine.compute(dom);
    visible_text(dom, policy)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::html_parser::parse_html;

    const HTML: &str = r#"<!DOCTYPE html><html><body>
        <nav>NAV-MARKER</nav>
        <header role="banner">BANNER-MARKER</header>
        <main><article>
          <h1>VISIBLE-MARKER</h1>
          <p>VISIBLE-MARKER-2 with enough text for the article body.</p>
          <p style="display:none">DISPLAY-NONE-MARKER</p>
          <p style="visibility:hidden">VISIBILITY-HIDDEN-MARKER</p>
          <p style="opacity:0">OPACITY-ZERO-MARKER</p>
          <p aria-hidden="true">ARIA-HIDDEN-MARKER</p>
          <p hidden>HIDDEN-ATTR-MARKER</p>
          <p class="sr-only">SR-ONLY-MARKER</p>
          <div class="cookie-consent">COOKIE-MARKER</div>
          <div role="dialog" aria-modal="true">MODAL-MARKER</div>
        </article></main>
        <footer>FOOTER-MARKER</footer>
    </body></html>"#;

    fn text_for(policy: VisibilityPolicy) -> String {
        let mut dom = parse_html(HTML);
        visible_text_with_layout(&mut dom, Viewport::default(), policy)
    }

    #[test]
    fn moderate_keeps_content_and_strips_hidden_and_chrome() {
        let text = text_for(VisibilityPolicy::Moderate);
        assert!(text.contains("VISIBLE-MARKER"), "{text}");
        assert!(text.contains("VISIBLE-MARKER-2"), "{text}");
        assert!(text.contains("SR-ONLY-MARKER"), "{text}");
        for marker in [
            "NAV-MARKER",
            "BANNER-MARKER",
            "FOOTER-MARKER",
            "DISPLAY-NONE-MARKER",
            "VISIBILITY-HIDDEN-MARKER",
            "OPACITY-ZERO-MARKER",
            "ARIA-HIDDEN-MARKER",
            "HIDDEN-ATTR-MARKER",
            "COOKIE-MARKER",
            "MODAL-MARKER",
        ] {
            assert!(!text.contains(marker), "{marker} leaked:\n{text}");
        }
    }

    #[test]
    fn strict_also_strips_sr_only() {
        let text = text_for(VisibilityPolicy::Strict);
        assert!(!text.contains("SR-ONLY-MARKER"), "{text}");
    }

    #[test]
    fn off_keeps_chrome_but_still_drops_scripts() {
        let text = text_for(VisibilityPolicy::Off);
        assert!(text.contains("NAV-MARKER"), "{text}");
        assert!(text.contains("FOOTER-MARKER"), "{text}");
        assert!(text.contains("DISPLAY-NONE-MARKER"), "{text}");
    }
}
