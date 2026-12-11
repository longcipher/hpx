use std::sync::{Arc, LazyLock};

use blitz_dom::{BaseDocument, DocumentConfig, StyleThreading};
use blitz_html::{HtmlDocument, HtmlProvider};
use parley::{FontContext, fontique::Blob};

use crate::dom::Dom;

/// Process-wide font collection reused by every parsed document.
///
/// `DocumentConfig::default()` leaves `font_ctx` empty, so `blitz-dom`
/// constructs a fresh `FontContext` for every document. That constructor
/// discovers the system fonts, which measured at ~66 ms per `parse_html`
/// call and dominated parsing even for a 67-byte document. The collection
/// is built once here (including the bullet font `blitz-dom` normally
/// registers) and cloned per document; `Collection` is not shared, so a
/// document's font registrations stay local to its clone.
static FONT_CONTEXT: LazyLock<FontContext> = LazyLock::new(|| {
    let mut font_ctx = FontContext::default();
    font_ctx
        .collection
        .register_fonts(Blob::new(Arc::new(blitz_dom::BULLET_FONT) as _), None);
    font_ctx
});

#[cfg_attr(feature = "hotpath", hotpath::measure)]
pub fn parse_html(html: &str) -> Dom {
    // `HtmlDocument::from_html` parses the initial document directly, but
    // `set_inner_html` goes through `DocumentConfig::html_parser_provider`.
    // Without this the provider stays `None`/dummy and `innerHTML = ...` is a
    // silent no-op.
    let config = DocumentConfig {
        style_threading: StyleThreading::Sequential,
        base_url: Some("http://localhost".to_string()),
        html_parser_provider: Some(Arc::new(HtmlProvider)),
        font_ctx: Some(FONT_CONTEXT.clone()),
        ..Default::default()
    };
    let html_doc = HtmlDocument::from_html(html, config);
    let base: BaseDocument = html_doc.into();
    Dom::from_base(base)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dom::{DomElement, NodeId, QualName};

    fn find_child_by_tag(dom: &Dom, parent: NodeId, tag: &str) -> NodeId {
        dom.child_elements(parent)
            .into_iter()
            .find(|&id| {
                dom.get(id)
                    .map(|n| n.is_element_with_tag(tag))
                    .unwrap_or(false)
            })
            .unwrap()
    }

    #[test]
    fn parse_basic_html() {
        let dom = parse_html("<html><body><h1>Hello</h1></body></html>");
        let children = dom.children(dom.document());
        assert!(!children.is_empty(), "Document should have children");
    }

    #[test]
    fn parse_has_html_element() {
        let dom = parse_html("<html><head></head><body><p>Test</p></body></html>");
        let doc_children = dom.child_elements(dom.document());
        assert!(!doc_children.is_empty());

        let html_el = DomElement::new(&dom, doc_children[0]).unwrap();
        assert_eq!(html_el.local_name(), "html");
    }

    #[test]
    fn parse_text_content() {
        let dom = parse_html("<html><body><p>Hello world</p></body></html>");
        let html = dom.child_elements(dom.document())[0];
        let body = find_child_by_tag(&dom, html, "body");
        let p = dom.child_elements(body)[0];
        assert_eq!(dom.text_content(p), "Hello world");
    }

    #[test]
    fn parse_attributes() {
        let dom = parse_html("<div id=\"main\" class=\"container\">test</div>");
        let html = dom.child_elements(dom.document())[0];
        let body = find_child_by_tag(&dom, html, "body");
        let div = dom.child_elements(body)[0];
        let el = DomElement::new(&dom, div).unwrap();

        assert_eq!(el.id(), Some("main"));
        assert!(el.has_class("container"));
    }

    #[test]
    fn parse_nested_structure() {
        let dom = parse_html("<html><body><div><span>a</span><span>b</span></div></body></html>");
        let html = dom.child_elements(dom.document())[0];
        let body = find_child_by_tag(&dom, html, "body");
        let div = find_child_by_tag(&dom, body, "div");

        let spans = dom.child_elements(div);
        assert!(!spans.is_empty(), "expected at least 1 span");
        assert_eq!(dom.text_content(div), "ab");
    }

    #[test]
    fn bdd_parse_simple_html_via_parser() {
        let dom = parse_html("<html><body><h1>Hello</h1></body></html>");
        assert!(dom.get(dom.document()).is_some());

        let html = dom.child_elements(dom.document())[0];
        let body = find_child_by_tag(&dom, html, "body");
        let h1 = find_child_by_tag(&dom, body, "h1");

        assert_eq!(dom.text_content(h1), "Hello");
    }

    #[test]
    fn bdd_query_elements_via_parser() {
        let dom = parse_html("<div class='content'><p>First</p><p>Second</p></div>");
        let ps = dom.get_elements_by_tag_name(dom.document(), "p");
        assert_eq!(ps.len(), 2);
        assert_eq!(dom.text_content(ps[0]), "First");
    }

    #[test]
    fn bdd_mutate_dom_via_parser() {
        let dom = parse_html("<div><span>Old</span></div>");
        let html = dom.child_elements(dom.document())[0];
        let body = find_child_by_tag(&dom, html, "body");
        let div = find_child_by_tag(&dom, body, "div");

        let mut dom = dom;
        let p = dom.create_element(QualName::new("p"), vec![]);
        let text = dom.create_text("New".to_string());
        dom.append_child(div, p);
        dom.append_child(p, text);

        assert_eq!(dom.children(div).len(), 2);
    }

    /// The process-wide font collection is initialized lazily and cloned per
    /// document; concurrent parses must neither race the initialization nor
    /// share per-document font registrations.
    #[test]
    fn parse_html_is_safe_across_threads() {
        let html = "<html><body><p>Hello</p></body></html>";
        std::thread::scope(|scope| {
            for _ in 0..8 {
                scope.spawn(|| {
                    for _ in 0..8 {
                        let dom = parse_html(html);
                        let document = dom.child_elements(dom.document())[0];
                        let body = find_child_by_tag(&dom, document, "body");
                        let paragraph = find_child_by_tag(&dom, body, "p");
                        assert_eq!(dom.text_content(paragraph), "Hello");
                    }
                });
            }
        });
    }
}
