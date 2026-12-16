use ahash::AHashSet;
use blitz_dom::{
    Attribute as BlitzAttribute, BaseDocument, DocumentConfig, ElementData as BlitzElementData,
    Node as BlitzNode, NodeData as BlitzNodeData, NodeId as BlitzNodeId, QualName as H5QualName,
    ns,
};

/// A CSS selector failed to parse or could not be applied.
///
/// The selector engine is `stylo` (via `blitz-dom`), whose error type is an
/// opaque implementation detail. Wrapping its diagnostic keeps the public API
/// free of bare `String` errors and lets callers distinguish a selector fault
/// from other DOM failures.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("invalid CSS selector: {message}")]
pub struct SelectorError {
    message: String,
}

impl SelectorError {
    fn from_engine(error: impl std::fmt::Debug) -> Self {
        Self {
            message: format!("{error:?}"),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct NodeId(pub(crate) u64);

impl NodeId {
    #[must_use]
    pub fn from_raw(v: u32) -> Self {
        // JS-side raw IDs are slot indices (low 32 bits) with no version.
        // Reconstruct a blitz NodeId using only the index; the version is
        // resolved at lookup time by `BaseDocument::get_node` (returns None
        // for stale versions).
        Self(u64::from(v))
    }

    #[must_use]
    pub fn to_raw(self) -> u32 {
        // Expose only the slot index to JS. The version lives in the high
        // 32 bits and is an internal detail of the blitz DOM.
        #[expect(clippy::cast_possible_truncation, reason = "extracting slot index")]
        {
            self.0 as u32
        }
    }

    /// Convert to `f64` for JS interop. Carries the full 64-bit value
    /// (slot index + version) so versioned NodeIds round-trip through JS
    /// numbers, which can represent integers up to 2^53 exactly. Use this
    /// instead of [`to_raw`](Self::to_raw) when the version must survive a
    /// hop through JavaScript (e.g. the document node has a non-zero
    /// version and `from_raw(0)` would not resolve).
    #[must_use]
    pub fn to_f64(self) -> f64 {
        self.0 as f64
    }

    /// Reconstruct a NodeId from an `f64` produced by [`to_f64`](Self::to_f64).
    #[must_use]
    pub fn from_f64(v: f64) -> Self {
        Self(v as u64)
    }

    /// Convert to the blitz-dom node id.
    ///
    /// The full 64-bit value (slot index + version) round-trips through
    /// `BlitzNodeId::from_u64`, so versioned ids stay resolvable across the
    /// boundary instead of being truncated to a bare slot index.
    pub(crate) fn to_blitz(self) -> BlitzNodeId {
        BlitzNodeId::from_u64(self.0)
    }

    /// Wrap a blitz-dom node id in our local newtype.
    pub(crate) fn from_blitz(id: BlitzNodeId) -> Self {
        Self(id.as_u64())
    }
}

/// Iterator over the children of a node, reading directly from the
/// underlying `BaseDocument` children vec without allocating.
pub struct ChildrenIter<'a> {
    iter: std::slice::Iter<'a, BlitzNodeId>,
}

impl Iterator for ChildrenIter<'_> {
    type Item = NodeId;
    fn next(&mut self) -> Option<NodeId> {
        self.iter.next().map(|&id| NodeId::from_blitz(id))
    }
    fn size_hint(&self) -> (usize, Option<usize>) {
        self.iter.size_hint()
    }
}

impl DoubleEndedIterator for ChildrenIter<'_> {
    fn next_back(&mut self) -> Option<NodeId> {
        self.iter.next_back().map(|&id| NodeId::from_blitz(id))
    }
}

impl ExactSizeIterator for ChildrenIter<'_> {}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QualName {
    pub ns: Option<String>,
    pub local: String,
}

impl QualName {
    pub fn new(local: impl Into<String>) -> Self {
        Self {
            ns: None,
            local: local.into(),
        }
    }

    pub fn with_ns(ns: impl Into<String>, local: impl Into<String>) -> Self {
        Self {
            ns: Some(ns.into()),
            local: local.into(),
        }
    }
}

impl QualName {
    fn to_h5(&self) -> H5QualName {
        let ns = match &self.ns {
            Some(ns) => ns.as_str().into(),
            None => ns!(html),
        };
        H5QualName::new(None, ns, self.local.as_str().into())
    }

    fn from_h5(qn: &H5QualName) -> Self {
        let ns_str = qn.ns.to_string();
        let ns = if ns_str.is_empty() || ns_str == "http://www.w3.org/1999/xhtml" {
            None
        } else {
            Some(ns_str)
        };
        Self {
            ns,
            local: qn.local.to_string(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Attribute {
    pub name: QualName,
    pub value: String,
}

impl Attribute {
    pub(crate) fn to_blitz(&self) -> BlitzAttribute {
        BlitzAttribute {
            name: self.name.to_h5(),
            value: self.value.clone(),
        }
    }
}

#[derive(Debug, Clone)]
pub enum NodeData {
    Document,
    DocumentType {
        name: String,
        public_id: String,
        system_id: String,
    },
    Element(ElementData),
    Text(String),
    Comment(String),
    ProcessingInstruction {
        target: String,
        data: String,
    },
    DocumentFragment,
    ShadowRoot {
        mode: ShadowRootMode,
        host: NodeId,
    },
}

#[derive(Debug, Clone)]
pub struct ElementData {
    pub name: QualName,
    pub attrs: Vec<Attribute>,
    pub shadow_root: Option<NodeId>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShadowRootMode {
    Open,
    Closed,
}

#[derive(Debug, Clone)]
pub struct Node {
    pub id: NodeId,
    pub data: NodeData,
    pub parent: Option<NodeId>,
    pub first_child: Option<NodeId>,
    pub last_child: Option<NodeId>,
    pub prev_sibling: Option<NodeId>,
    pub next_sibling: Option<NodeId>,
}

impl Node {
    pub fn is_element(&self) -> bool {
        matches!(self.data, NodeData::Element(_))
    }

    pub fn as_element(&self) -> Option<&ElementData> {
        match &self.data {
            NodeData::Element(data) => Some(data),
            _ => None,
        }
    }

    pub fn as_element_mut(&mut self) -> Option<&mut ElementData> {
        match &mut self.data {
            NodeData::Element(data) => Some(data),
            _ => None,
        }
    }

    pub fn as_text(&self) -> Option<&str> {
        match &self.data {
            NodeData::Text(t) => Some(t),
            _ => None,
        }
    }

    pub fn is_element_with_tag(&self, tag: &str) -> bool {
        match &self.data {
            NodeData::Element(e) => e.name.local.eq_ignore_ascii_case(tag),
            _ => false,
        }
    }
}

/// Lightweight borrowed reference to a DOM node that reads directly from the
/// underlying `BaseDocument`. Does **not** allocate `Vec<Attribute>`, `String`
/// for `QualName`, or compute sibling positions — unlike [`Dom::get`].
#[derive(Clone, Copy)]
pub struct NodeRef<'a> {
    dom: &'a Dom,
    id: NodeId,
}

impl<'a> NodeRef<'a> {
    pub fn id(&self) -> NodeId {
        self.id
    }

    fn blitz_data(&self) -> Option<&'a BlitzNodeData> {
        self.dom.inner.get_node(self.id.to_blitz()).map(|n| &n.data)
    }

    pub fn is_element(&self) -> bool {
        matches!(
            self.blitz_data(),
            Some(BlitzNodeData::Element(_) | BlitzNodeData::AnonymousBlock(_))
        )
    }

    pub fn is_text(&self) -> bool {
        matches!(self.blitz_data(), Some(BlitzNodeData::Text(_)))
    }

    pub fn is_comment(&self) -> bool {
        matches!(self.blitz_data(), Some(BlitzNodeData::Comment { .. }))
    }

    pub fn is_document(&self) -> bool {
        matches!(self.blitz_data(), Some(BlitzNodeData::Document(_)))
    }

    pub fn text(&self) -> Option<&'a str> {
        match self.blitz_data() {
            Some(BlitzNodeData::Text(t)) => Some(&t.content),
            _ => None,
        }
    }

    pub fn tag_name(&self) -> Option<&'a str> {
        match self.blitz_data() {
            Some(BlitzNodeData::Element(e) | BlitzNodeData::AnonymousBlock(e)) => {
                Some(&e.name.local)
            }
            _ => None,
        }
    }

    pub fn get_attr(&self, name: &str) -> Option<&'a str> {
        match self.blitz_data() {
            Some(BlitzNodeData::Element(e) | BlitzNodeData::AnonymousBlock(e)) => e
                .attrs
                .iter()
                .find(|a| &*a.name.local == name)
                .map(|a| a.value.as_str()),
            _ => None,
        }
    }

    pub fn has_class(&self, class: &str) -> bool {
        self.get_attr("class")
            .is_some_and(|v| v.split_whitespace().any(|c| c == class))
    }

    pub fn first_child(&self) -> Option<NodeId> {
        self.dom
            .inner
            .get_node(self.id.to_blitz())
            .and_then(|n| n.children.first().map(|&c| NodeId::from_blitz(c)))
    }

    pub fn next_sibling(&self) -> Option<NodeId> {
        let node = self.dom.inner.get_node(self.id.to_blitz())?;
        let parent_id = node.parent?;
        let parent = self.dom.inner.get_node(parent_id)?;
        let pos = parent
            .children
            .iter()
            .position(|&c| c == self.id.to_blitz())?;
        parent.children.get(pos + 1).map(|&c| NodeId::from_blitz(c))
    }

    pub fn parent(&self) -> Option<NodeId> {
        self.dom
            .inner
            .get_node(self.id.to_blitz())
            .and_then(|n| n.parent.map(NodeId::from_blitz))
    }

    pub fn node_type(&self) -> u32 {
        match self.blitz_data() {
            Some(BlitzNodeData::Element(_) | BlitzNodeData::AnonymousBlock(_)) => 1,
            Some(BlitzNodeData::Text(_)) => 3,
            Some(BlitzNodeData::Comment { .. }) => 8,
            Some(BlitzNodeData::Document(_)) => 9,
            None => 0,
        }
    }
}

impl std::fmt::Debug for NodeRef<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.blitz_data() {
            Some(BlitzNodeData::Element(e) | BlitzNodeData::AnonymousBlock(e)) => {
                write!(f, "<{}", e.name.local)?;
                for attr in e.attrs.iter() {
                    write!(f, " {}=\"{}\"", attr.name.local, attr.value)?;
                }
                write!(f, ">")
            }
            Some(BlitzNodeData::Text(t)) => write!(f, "Text({:?})", t.content),
            Some(BlitzNodeData::Comment { contents }) => write!(f, "Comment({contents:?})"),
            Some(BlitzNodeData::Document(_)) => write!(f, "Document"),
            None => write!(f, "NodeRef(<invalid {}>)", self.id.0),
        }
    }
}

pub struct Dom {
    inner: BaseDocument,
}

const WALK_LIMIT: usize = 2_000_000;
const ANCESTOR_LIMIT: usize = 10_000;

impl Dom {
    pub fn new() -> Self {
        let config = DocumentConfig {
            style_threading: blitz_dom::StyleThreading::Sequential,
            ..Default::default()
        };
        let inner = BaseDocument::new(config);
        Self { inner }
    }

    pub fn from_base(inner: BaseDocument) -> Self {
        Self { inner }
    }

    pub fn document(&self) -> NodeId {
        NodeId::from_blitz(self.inner.root_node().id)
    }

    pub fn inner(&self) -> &BaseDocument {
        &self.inner
    }

    pub fn inner_mut(&mut self) -> &mut BaseDocument {
        &mut self.inner
    }

    /// Returns a lightweight borrowed reference to a node without allocating.
    pub fn node_ref(&self, id: NodeId) -> NodeRef<'_> {
        NodeRef { dom: self, id }
    }

    /// Returns an iterator over the children of a node, reading directly
    /// from the `BaseDocument` children vec without allocating.
    pub fn children_of(&self, id: NodeId) -> ChildrenIter<'_> {
        let slice = self
            .inner
            .get_node(id.to_blitz())
            .map_or(&[][..], |n| n.children.as_slice());
        ChildrenIter { iter: slice.iter() }
    }

    #[cfg_attr(feature = "hotpath", hotpath::measure)]
    pub fn get(&self, id: NodeId) -> Option<Node> {
        let blitz_node = self.inner.get_node(id.to_blitz())?;
        Some(self.convert_node(blitz_node))
    }

    pub fn get_mut(&mut self, id: NodeId) -> Option<&mut BaseDocument> {
        self.inner.get_node_mut(id.to_blitz())?;
        Some(&mut self.inner)
    }

    pub fn len(&self) -> usize {
        self.inner.tree().len()
    }

    pub fn is_empty(&self) -> bool {
        self.inner.tree().is_empty()
    }

    pub fn create_element(&mut self, name: QualName, attrs: Vec<Attribute>) -> NodeId {
        let blitz_attrs: Vec<BlitzAttribute> = attrs.iter().map(|a| a.to_blitz()).collect();
        let h5_name = name.to_h5();
        let elem_data = BlitzElementData::new(h5_name, blitz_attrs);
        let id = self
            .inner
            .create_node(BlitzNodeData::Element(Box::new(elem_data)));
        NodeId::from_blitz(id)
    }

    pub fn create_text(&mut self, text: String) -> NodeId {
        let id = self.inner.create_text_node(&text);
        NodeId::from_blitz(id)
    }

    pub fn create_comment(&mut self, text: String) -> NodeId {
        let id = self
            .inner
            .create_node(BlitzNodeData::Comment { contents: text });
        NodeId::from_blitz(id)
    }

    pub fn create_document_fragment(&mut self) -> NodeId {
        let id = self
            .inner
            .create_node(BlitzNodeData::Document(Box::default()));
        NodeId::from_blitz(id)
    }

    pub fn create_shadow_root(&mut self, _host: NodeId, _mode: ShadowRootMode) -> NodeId {
        let id = self
            .inner
            .create_node(BlitzNodeData::Document(Box::default()));
        NodeId::from_blitz(id)
    }

    pub fn allocate_pi(&mut self, _target: String, _data: String) -> NodeId {
        let id = self.inner.create_node(BlitzNodeData::Comment {
            contents: String::new(),
        });
        NodeId::from_blitz(id)
    }

    pub fn create_doctype(
        &mut self,
        _name: String,
        _public_id: String,
        _system_id: String,
    ) -> NodeId {
        let id = self
            .inner
            .create_node(BlitzNodeData::Document(Box::default()));
        NodeId::from_blitz(id)
    }

    pub fn append_child(&mut self, parent: NodeId, child: NodeId) {
        if self.inner.get_node(parent.to_blitz()).is_none()
            || self.inner.get_node(child.to_blitz()).is_none()
        {
            return;
        }
        if self.is_inclusive_ancestor(child, parent) {
            return;
        }
        // Route through blitz's mutator so `IS_IN_DOCUMENT` flags, style
        // damage and the id map are maintained for the moved subtree.
        // Detaching from the old parent is handled by the mutator itself.
        self.inner
            .mutate()
            .append_children(parent.to_blitz(), &[child.to_blitz()]);
    }

    pub fn insert_before(&mut self, parent: NodeId, child: NodeId, reference: NodeId) {
        if self.inner.get_node(parent.to_blitz()).is_none()
            || self.inner.get_node(child.to_blitz()).is_none()
            || self.inner.get_node(reference.to_blitz()).is_none()
        {
            return;
        }
        // `insertBefore(c, c)` leaves the tree unchanged per the DOM spec.
        // blitz cannot express it: `insert_nodes_before` detaches the child
        // first and then unwraps the index of the anchor it just removed, and
        // that panic inside a deno_core op aborts the whole process.
        if child == reference || self.is_inclusive_ancestor(child, parent) {
            return;
        }
        // Only insert relative to `reference` when it actually lives under
        // `parent`; otherwise fall back to appending (matching the previous
        // behaviour of scanning `parent.children` for the reference).
        let reference_is_child = self
            .inner
            .get_node(reference.to_blitz())
            .and_then(|n| n.parent)
            == Some(parent.to_blitz());
        let mut mutator = self.inner.mutate();
        if reference_is_child {
            mutator.insert_nodes_before(reference.to_blitz(), &[child.to_blitz()]);
        } else {
            mutator.append_children(parent.to_blitz(), &[child.to_blitz()]);
        }
    }

    /// Whether `ancestor` is `node` itself or one of its ancestors.
    ///
    /// Inserting a node under itself or its own descendant is a
    /// HierarchyRequestError in the DOM spec. blitz performs it anyway and
    /// links the node into a parent cycle, detached from the document, so
    /// callers must refuse it. A chain longer than `ANCESTOR_LIMIT` counts
    /// as an ancestor match, so the insertion is refused rather than risked.
    fn is_inclusive_ancestor(&self, ancestor: NodeId, node: NodeId) -> bool {
        let target = ancestor.to_blitz();
        let mut current = Some(node.to_blitz());
        for _ in 0..ANCESTOR_LIMIT {
            match current {
                Some(id) if id == target => return true,
                Some(id) => current = self.inner.get_node(id).and_then(|n| n.parent),
                None => return false,
            }
        }
        true
    }

    pub fn detach(&mut self, id: NodeId) {
        if self.inner.get_node(id.to_blitz()).is_none() {
            return;
        }
        // `remove_node` severs the parent link while keeping the (sub)tree
        // alive, and clears `IS_IN_DOCUMENT`/interaction state via the
        // mutator so stale flags never linger on detached subtrees.
        self.inner.mutate().remove_node(id.to_blitz());
    }

    /// Set an attribute through blitz-dom's mutator.
    pub fn set_attribute(&mut self, id: NodeId, name: &str, value: &str) {
        if self.inner.get_node(id.to_blitz()).is_none() {
            return;
        }
        // HTML attributes have no namespace; using `ns!(html)` here appends a
        // second attribute instead of replacing the parsed one.
        self.inner.mutate().set_attribute(
            id.to_blitz(),
            H5QualName::new(None, ns!(), name.into()),
            value,
        );
    }

    /// Remove an attribute through blitz-dom's mutator.
    pub fn remove_attribute(&mut self, id: NodeId, name: &str) {
        if self.inner.get_node(id.to_blitz()).is_none() {
            return;
        }
        self.inner
            .mutate()
            .clear_attribute(id.to_blitz(), H5QualName::new(None, ns!(), name.into()));
    }

    /// Replace a node's children with parsed HTML.
    pub fn set_inner_html(&mut self, id: NodeId, html: &str) {
        if self.inner.get_node(id.to_blitz()).is_none() {
            return;
        }
        self.inner.mutate().set_inner_html(id.to_blitz(), html);
    }

    /// Resolve a CSS selector against a subtree with Stylo's selector engine.
    ///
    /// Returns `Err` for a syntactically invalid selector so the JS layer can
    /// throw `SyntaxError` instead of silently returning null.
    pub fn query_selector(
        &self,
        root: NodeId,
        selector: &str,
    ) -> Result<Option<NodeId>, SelectorError> {
        self.inner
            .query_selector_in(root.to_blitz(), selector)
            .map(|id| id.map(NodeId::from_blitz))
            .map_err(SelectorError::from_engine)
    }

    /// Resolve all matches for a CSS selector against a subtree.
    pub fn query_selector_all(
        &self,
        root: NodeId,
        selector: &str,
    ) -> Result<Vec<NodeId>, SelectorError> {
        self.inner
            .query_selector_all_in(root.to_blitz(), selector)
            .map(|ids| ids.into_iter().map(NodeId::from_blitz).collect())
            .map_err(SelectorError::from_engine)
    }

    /// Test whether a node matches a CSS selector.
    pub fn matches_selector(&self, node: NodeId, selector: &str) -> Result<bool, SelectorError> {
        self.inner
            .matches_selector(node.to_blitz(), selector)
            .map_err(SelectorError::from_engine)
    }

    /// Maximum recursion depth for `remove` to prevent stack overflow on
    /// malicious or pathological DOM trees.
    const MAX_REMOVE_DEPTH: usize = 10_000;

    pub fn remove(&mut self, id: NodeId) {
        self.remove_inner(id, 0);
    }

    fn remove_inner(&mut self, id: NodeId, depth: usize) {
        if depth > Self::MAX_REMOVE_DEPTH {
            tracing::warn!(
                depth = Self::MAX_REMOVE_DEPTH,
                "Dom::remove reached max depth, stopping recursion"
            );
            return;
        }
        self.detach(id);
        let children: Vec<BlitzNodeId> = self
            .inner
            .get_node(id.to_blitz())
            .map_or_default(|n| n.children.to_vec());
        for child_id in children {
            self.remove_inner(NodeId::from_blitz(child_id), depth + 1);
        }
    }

    pub fn reparent_children(&mut self, source: NodeId, target: NodeId) {
        if self.inner.get_node(source.to_blitz()).is_none()
            || self.inner.get_node(target.to_blitz()).is_none()
        {
            return;
        }
        self.inner
            .mutate()
            .reparent_children(source.to_blitz(), target.to_blitz());
    }

    pub fn children(&self, parent: NodeId) -> Vec<NodeId> {
        self.children_of(parent).collect()
    }

    pub fn child_elements(&self, parent: NodeId) -> Vec<NodeId> {
        self.children_of(parent)
            .filter(|&id| NodeRef { dom: self, id }.is_element())
            .collect()
    }

    #[cfg_attr(feature = "hotpath", hotpath::measure)]
    pub fn text_content(&self, id: NodeId) -> String {
        let mut result = String::new();
        self.collect_text(id, &mut result);
        result
    }

    #[cfg_attr(feature = "hotpath", hotpath::measure)]
    fn collect_text(&self, root: NodeId, result: &mut String) {
        let mut stack: Vec<NodeId> = vec![root];
        let mut visited: AHashSet<NodeId> = AHashSet::with_capacity(64);
        let mut steps: usize = 0;
        while let Some(id) = stack.pop() {
            if !visited.insert(id) {
                continue;
            }
            steps += 1;
            if steps > WALK_LIMIT {
                break;
            }
            let nr = NodeRef { dom: self, id };
            if let Some(text) = nr.text() {
                result.push_str(text);
            } else {
                stack.extend(self.children_of(id).rev());
            }
        }
    }

    pub fn set_text_content(&mut self, id: NodeId, text: &str) {
        let children: Vec<NodeId> = self.children(id);
        for child in children {
            self.remove(child);
        }
        if !text.is_empty() {
            let text_id = self.create_text(text.to_string());
            self.append_child(id, text_id);
        }
    }

    /// Collect text content of inline `<script>` elements (no `src`
    /// attribute) in document order.
    pub fn collect_inline_scripts(&self) -> Vec<String> {
        let mut scripts = Vec::new();
        for script_id in self.get_elements_by_tag_name(self.document(), "script") {
            if let Some(el) = DomElement::new(self, script_id)
                && el.attr("src").is_none()
            {
                let content = self.text_content(script_id);
                if !content.is_empty() {
                    scripts.push(content);
                }
            }
        }
        scripts
    }

    /// Inject external stylesheets as `<style>` tags in `<head>`.
    pub fn inject_stylesheets(&mut self, css_texts: &[String]) {
        let html_el = self
            .child_elements(self.document())
            .into_iter()
            .find(|&id| self.get(id).is_some_and(|n| n.is_element_with_tag("html")));
        let head = html_el.and_then(|html| {
            self.get_elements_by_tag_name(html, "head")
                .into_iter()
                .next()
        });

        if let Some(head) = head {
            for css in css_texts {
                let style_el = self.create_element(QualName::new("style"), Vec::new());
                let text = self.create_text(css.clone());
                self.append_child(head, style_el);
                self.append_child(style_el, text);
            }
        }
    }

    pub fn get_element_by_id(&self, id_value: &str) -> Option<NodeId> {
        self.find_element(self.document(), &|nr| nr.get_attr("id") == Some(id_value))
    }

    pub fn get_elements_by_tag_name(&self, root: NodeId, tag: &str) -> Vec<NodeId> {
        let mut results = Vec::new();
        self.collect_elements(
            root,
            &|nr| nr.tag_name().is_some_and(|t| t.eq_ignore_ascii_case(tag)),
            &mut results,
        );
        results
    }

    pub fn get_elements_by_class_name(&self, root: NodeId, class: &str) -> Vec<NodeId> {
        let mut results = Vec::new();
        self.collect_elements(root, &|nr| nr.has_class(class), &mut results);
        results
    }

    pub fn serialize_html(&self, id: NodeId) -> String {
        let mut out = String::new();
        self.serialize_node(id, &mut out);
        out
    }

    pub fn serialize_inner_html(&self, id: NodeId) -> String {
        let mut out = String::new();
        if self.inner.get_node(id.to_blitz()).is_none() {
            return out;
        }
        for c in self.children_of(id) {
            self.serialize_node(c, &mut out);
        }
        out
    }

    #[cfg_attr(feature = "hotpath", hotpath::measure)]
    fn serialize_node(&self, root: NodeId, out: &mut String) {
        enum SerWork {
            Open(NodeId),
            Close(NodeId),
        }
        const VOID_ELEMENTS: &[&str] = &[
            "area", "base", "br", "col", "embed", "hr", "img", "input", "link", "meta", "param",
            "source", "track", "wbr",
        ];

        let mut stack: Vec<SerWork> = vec![SerWork::Open(root)];
        let mut visited: AHashSet<NodeId> = AHashSet::with_capacity(64);
        let mut steps: usize = 0;
        while let Some(work) = stack.pop() {
            match work {
                SerWork::Close(id) => {
                    if let Some(blitz_node) = self.inner.get_node(id.to_blitz())
                        && let BlitzNodeData::Element(e) | BlitzNodeData::AnonymousBlock(e) =
                            &blitz_node.data
                    {
                        out.push_str("</");
                        out.push_str(&e.name.local);
                        out.push('>');
                    }
                }
                SerWork::Open(id) => {
                    if !visited.insert(id) {
                        continue;
                    }
                    steps += 1;
                    if steps > WALK_LIMIT {
                        break;
                    }
                    let blitz_node = match self.inner.get_node(id.to_blitz()) {
                        Some(n) => n,
                        None => continue,
                    };
                    match &blitz_node.data {
                        BlitzNodeData::Element(e) | BlitzNodeData::AnonymousBlock(e) => {
                            out.push('<');
                            out.push_str(&e.name.local);
                            for attr in e.attrs.iter() {
                                out.push(' ');
                                out.push_str(&attr.name.local);
                                out.push_str("=\"");
                                out.push_str(
                                    &attr.value.replace('&', "&amp;").replace('"', "&quot;"),
                                );
                                out.push('"');
                            }
                            out.push('>');
                            let tag: &str = &e.name.local;
                            if !VOID_ELEMENTS.contains(&tag) {
                                stack.push(SerWork::Close(id));
                            }
                            for c in self.children_of(id).rev() {
                                stack.push(SerWork::Open(c));
                            }
                        }
                        BlitzNodeData::Text(t) => {
                            out.push_str(
                                &t.content
                                    .replace('&', "&amp;")
                                    .replace('<', "&lt;")
                                    .replace('>', "&gt;"),
                            );
                        }
                        BlitzNodeData::Comment { contents } => {
                            out.push_str("<!--");
                            out.push_str(contents);
                            out.push_str("-->");
                        }
                        BlitzNodeData::Document(_) => {
                            for c in self.children_of(id).rev() {
                                stack.push(SerWork::Open(c));
                            }
                        }
                    }
                }
            }
        }
    }

    pub fn merge_subtree(&mut self, source: &Self, source_root: NodeId) -> NodeId {
        fn create_from(this: &mut Dom, source: &Dom, src_id: NodeId) -> Option<NodeId> {
            let src = source.get(src_id)?;
            Some(match &src.data {
                NodeData::Element(elem) => {
                    this.create_element(elem.name.clone(), elem.attrs.clone())
                }
                NodeData::Text(t) => this.create_text(t.clone()),
                NodeData::Comment(t) => this.create_comment(t.clone()),
                NodeData::DocumentFragment | NodeData::Document => this.create_document_fragment(),
                _ => this.create_document_fragment(),
            })
        }

        let new_root = match create_from(self, source, source_root) {
            Some(id) => id,
            None => return self.create_document_fragment(),
        };

        let mut queue: Vec<(NodeId, NodeId)> = Vec::new();
        let mut visited: AHashSet<NodeId> = AHashSet::with_capacity(64);
        visited.insert(source_root);

        for c in source.children_of(source_root) {
            queue.push((c, new_root));
        }

        let mut steps: usize = 0;
        let mut i = 0usize;
        while i < queue.len() {
            let (src_id, dest_parent) = queue[i];
            i += 1;
            steps += 1;
            if steps > WALK_LIMIT {
                break;
            }
            if !visited.insert(src_id) {
                continue;
            }
            let new_id = match create_from(self, source, src_id) {
                Some(id) => id,
                None => continue,
            };
            self.append_child(dest_parent, new_id);
            for c in source.children_of(src_id) {
                queue.push((c, new_id));
            }
        }

        new_root
    }

    pub fn node_type(&self, id: NodeId) -> u32 {
        NodeRef { dom: self, id }.node_type()
    }

    fn find_element(
        &self,
        root: NodeId,
        predicate: &dyn Fn(&NodeRef<'_>) -> bool,
    ) -> Option<NodeId> {
        let mut stack: Vec<NodeId> = self.children_of(root).rev().collect();
        let mut visited: AHashSet<NodeId> = AHashSet::with_capacity(64);
        let mut steps: usize = 0;
        while let Some(id) = stack.pop() {
            if !visited.insert(id) {
                continue;
            }
            steps += 1;
            if steps > WALK_LIMIT {
                break;
            }
            let nr = NodeRef { dom: self, id };
            if predicate(&nr) {
                return Some(id);
            }
            stack.extend(self.children_of(id).rev());
        }
        None
    }

    fn collect_elements(
        &self,
        root: NodeId,
        predicate: &dyn Fn(&NodeRef<'_>) -> bool,
        results: &mut Vec<NodeId>,
    ) {
        let mut stack: Vec<NodeId> = self.children_of(root).rev().collect();
        let mut visited: AHashSet<NodeId> = AHashSet::with_capacity(64);
        let mut steps: usize = 0;
        while let Some(id) = stack.pop() {
            if !visited.insert(id) {
                continue;
            }
            steps += 1;
            if steps > WALK_LIMIT {
                break;
            }
            let nr = NodeRef { dom: self, id };
            if predicate(&nr) {
                results.push(id);
            }
            stack.extend(self.children_of(id).rev());
        }
    }

    #[cfg_attr(feature = "hotpath", hotpath::measure)]
    fn convert_node(&self, blitz_node: &BlitzNode) -> Node {
        let id = NodeId::from_blitz(blitz_node.id);
        let parent = blitz_node.parent.map(NodeId::from_blitz);
        let children: Vec<NodeId> = blitz_node
            .children
            .iter()
            .map(|&c| NodeId::from_blitz(c))
            .collect();
        let first_child = children.first().copied();
        let last_child = children.last().copied();
        let prev_sibling = blitz_node
            .parent
            .and_then(|pid| self.inner.get_node(pid))
            .and_then(|parent| {
                let pos = parent.children.iter().position(|&c| c == blitz_node.id)?;
                if pos > 0 {
                    parent.children.get(pos - 1).map(|&c| NodeId::from_blitz(c))
                } else {
                    None
                }
            });
        let next_sibling = blitz_node
            .parent
            .and_then(|pid| self.inner.get_node(pid))
            .and_then(|parent| {
                let pos = parent.children.iter().position(|&c| c == blitz_node.id)?;
                parent.children.get(pos + 1).map(|&c| NodeId::from_blitz(c))
            });
        let data = match &blitz_node.data {
            BlitzNodeData::Document(_) => NodeData::Document,
            BlitzNodeData::Element(e) => {
                let name = QualName::from_h5(&e.name);
                let attrs = e
                    .attrs
                    .iter()
                    .map(|a| Attribute {
                        name: QualName::from_h5(&a.name),
                        value: a.value.clone(),
                    })
                    .collect();
                NodeData::Element(ElementData {
                    name,
                    attrs,
                    shadow_root: None,
                })
            }
            BlitzNodeData::AnonymousBlock(e) => {
                let name = QualName::from_h5(&e.name);
                let attrs = e
                    .attrs
                    .iter()
                    .map(|a| Attribute {
                        name: QualName::from_h5(&a.name),
                        value: a.value.clone(),
                    })
                    .collect();
                NodeData::Element(ElementData {
                    name,
                    attrs,
                    shadow_root: None,
                })
            }
            BlitzNodeData::Text(t) => NodeData::Text(t.content.clone()),
            BlitzNodeData::Comment { contents } => NodeData::Comment(contents.clone()),
        };
        Node {
            id,
            data,
            parent,
            first_child,
            last_child,
            prev_sibling,
            next_sibling,
        }
    }
}

impl Default for Dom {
    fn default() -> Self {
        Self::new()
    }
}

impl std::fmt::Debug for Dom {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let mut s = f.debug_struct("Dom");
        s.field("len", &self.inner.tree().len());
        s.finish()
    }
}

#[derive(Clone)]
pub struct DomElement<'a> {
    pub dom: &'a Dom,
    pub id: NodeId,
}

impl<'a> DomElement<'a> {
    pub fn new(dom: &'a Dom, id: NodeId) -> Option<Self> {
        let nr = NodeRef { dom, id };
        if !nr.is_element() {
            return None;
        }
        Some(Self { dom, id })
    }

    pub fn node_id(&self) -> NodeId {
        self.id
    }

    fn nr(&self) -> NodeRef<'a> {
        NodeRef {
            dom: self.dom,
            id: self.id,
        }
    }

    pub fn local_name(&self) -> &'a str {
        self.nr().tag_name().unwrap_or("")
    }

    pub fn id(&self) -> Option<&'a str> {
        self.nr().get_attr("id")
    }

    pub fn has_class(&self, name: &str) -> bool {
        self.nr().has_class(name)
    }

    pub fn has_attribute(&self, name: &str) -> bool {
        self.nr().get_attr(name).is_some()
    }

    pub fn attr(&self, name: &str) -> Option<&'a str> {
        self.nr().get_attr(name)
    }
}

impl std::fmt::Debug for DomElement<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let nr = self.nr();
        write!(f, "<{}", nr.tag_name().unwrap_or("?"))?;
        if let Some(BlitzNodeData::Element(e) | BlitzNodeData::AnonymousBlock(e)) = nr.blitz_data()
        {
            for attr in e.attrs.iter() {
                write!(f, " {}=\"{}\"", attr.name.local, attr.value)?;
            }
        }
        write!(f, ">")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn node_id_raw_roundtrip() {
        // from_raw/to_raw truncate to the low 32-bit slot index.
        assert_eq!(NodeId::from_raw(42).to_raw(), 42);
        assert_eq!(NodeId::from_raw(0).to_raw(), 0);
        assert_eq!(NodeId::from_raw(u32::MAX).to_raw(), u32::MAX);
    }

    #[test]
    fn node_id_version_survives_f64_not_raw() {
        // A versioned id (high 32 bits set) is preserved by to_f64/from_f64
        // — f64 represents integers exactly up to 2^53 — but to_raw drops
        // the version, exposing only the slot index.
        let versioned = NodeId((1u64 << 40) + 7);
        assert_eq!(NodeId::from_f64(versioned.to_f64()), versioned);
        assert_eq!(versioned.to_raw(), 7);
    }

    #[test]
    fn node_id_blitz_roundtrip() {
        let id = NodeId::from_raw(7);
        assert_eq!(NodeId::from_blitz(id.to_blitz()), id);
    }

    #[test]
    fn qual_name_default_ns_is_none() {
        let qn = QualName::new("div");
        assert_eq!(qn.ns, None);
        assert_eq!(qn.local, "div");
    }

    #[test]
    fn qual_name_with_ns() {
        let qn = QualName::with_ns("http://www.w3.org/2000/svg", "rect");
        assert_eq!(qn.ns.as_deref(), Some("http://www.w3.org/2000/svg"));
        assert_eq!(qn.local, "rect");
    }

    #[test]
    fn qual_name_html_ns_roundtrips_to_none() {
        // The HTML namespace is canonicalized to `None` on both directions.
        let qn = QualName::new("div");
        let roundtripped = QualName::from_h5(&qn.to_h5());
        assert_eq!(roundtripped.ns, None);
        assert_eq!(roundtripped.local, "div");
    }

    #[test]
    fn qual_name_custom_ns_roundtrips() {
        let qn = QualName::with_ns("http://example.com/ns", "foo");
        let roundtripped = QualName::from_h5(&qn.to_h5());
        assert_eq!(roundtripped.ns.as_deref(), Some("http://example.com/ns"));
        assert_eq!(roundtripped.local, "foo");
    }

    fn sample_node(data: NodeData, id: u32) -> Node {
        Node {
            id: NodeId::from_raw(id),
            data,
            parent: None,
            first_child: None,
            last_child: None,
            prev_sibling: None,
            next_sibling: None,
        }
    }

    #[test]
    fn node_element_accessors() {
        let elem = sample_node(
            NodeData::Element(ElementData {
                name: QualName::new("span"),
                attrs: vec![],
                shadow_root: None,
            }),
            1,
        );
        assert!(elem.is_element());
        assert!(elem.as_element().is_some());
        assert!(elem.as_text().is_none());
        assert!(elem.is_element_with_tag("span"));
        assert!(elem.is_element_with_tag("SPAN")); // case-insensitive
        assert!(!elem.is_element_with_tag("div"));
    }

    #[test]
    fn node_text_accessor() {
        let text = sample_node(NodeData::Text("hello".to_string()), 2);
        assert!(!text.is_element());
        assert!(text.as_element().is_none());
        assert_eq!(text.as_text(), Some("hello"));
    }

    #[test]
    fn dom_lifecycle() {
        let mut dom = Dom::new();
        let doc = dom.document();
        // A fresh Dom always contains its document root node.
        assert!(dom.get(doc).is_some());

        let el = dom.create_element(QualName::new("div"), vec![]);
        let text = dom.create_text("hi".to_string());

        let el_node = dom.get(el).expect("element retrievable");
        assert!(el_node.is_element());
        assert!(el_node.is_element_with_tag("div"));

        let text_node = dom.get(text).expect("text retrievable");
        assert_eq!(text_node.as_text(), Some("hi"));

        // node_ref reads the same data without allocating a Node.
        let nr = dom.node_ref(text);
        assert!(nr.is_text());
        assert_eq!(nr.text(), Some("hi"));

        // A stale/unknown id resolves to None rather than panicking.
        assert!(dom.get(NodeId::from_raw(u32::MAX)).is_none());
    }

    #[test]
    fn insert_before_with_child_as_reference_is_a_noop() {
        // Regression: blitz detached the child and then unwrapped the index
        // of the (same, now removed) anchor; inside a deno_core op that
        // panic aborted the process (`p.insertBefore(c, c)`).
        let mut dom = Dom::new();
        let parent = dom.create_element(QualName::new("div"), vec![]);
        let first = dom.create_element(QualName::new("span"), vec![]);
        let child = dom.create_element(QualName::new("p"), vec![]);
        dom.append_child(parent, first);
        dom.append_child(parent, child);

        dom.insert_before(parent, child, child);

        assert_eq!(dom.children(parent), vec![first, child]);
        assert_eq!(dom.node_ref(child).parent(), Some(parent));
    }

    #[test]
    fn inserting_a_node_into_its_own_subtree_is_refused() {
        // Regression: blitz linked the node into a parent cycle instead of
        // raising the spec's HierarchyRequestError.
        let mut dom = Dom::new();
        let outer = dom.create_element(QualName::new("div"), vec![]);
        let inner = dom.create_element(QualName::new("section"), vec![]);
        let leaf = dom.create_element(QualName::new("p"), vec![]);
        dom.append_child(outer, inner);
        dom.append_child(inner, leaf);

        dom.append_child(outer, outer);
        dom.append_child(inner, outer);
        dom.insert_before(outer, outer, inner);
        dom.insert_before(inner, outer, leaf);

        assert_eq!(dom.node_ref(outer).parent(), None);
        assert_eq!(dom.children(outer), vec![inner]);
        assert_eq!(dom.children(inner), vec![leaf]);
        assert_eq!(dom.node_ref(leaf).parent(), Some(inner));
    }
    #[test]
    fn dom_node_kinds_attributes_and_queries() {
        let mut dom = Dom::new();
        let doc = dom.document();
        let root = dom.create_element(QualName::new("div"), vec![]);
        dom.append_child(doc, root);

        let text = dom.create_text("hello".to_string());
        let comment = dom.create_comment("note".to_string());
        let fragment = dom.create_document_fragment();
        let shadow = dom.create_shadow_root(root, ShadowRootMode::Open);
        let pi = dom.allocate_pi("target".to_string(), "data".to_string());
        let doctype = dom.create_doctype("html".to_string(), String::new(), String::new());
        for node in [text, comment, fragment, shadow, pi, doctype] {
            assert!(dom.get(node).is_some());
        }

        dom.append_child(root, text);
        dom.append_child(root, comment);
        assert!(dom.node_ref(root).is_element());
        assert_eq!(dom.node_ref(root).tag_name(), Some("div"));
        assert!(dom.node_ref(text).is_text());
        assert_eq!(dom.node_ref(text).text(), Some("hello"));
        assert!(dom.node_ref(comment).is_comment());
        assert!(dom.node_ref(doc).is_document());
        assert_eq!(dom.node_ref(root).node_type(), 1);
        assert_eq!(dom.node_ref(text).node_type(), 3);
        assert_eq!(dom.node_ref(comment).node_type(), 8);
        assert_eq!(dom.node_ref(doc).node_type(), 9);

        dom.set_attribute(root, "id", "root");
        dom.set_attribute(root, "class", "a b");
        assert_eq!(dom.node_ref(root).get_attr("id"), Some("root"));
        assert!(dom.node_ref(root).has_class("a"));
        assert!(!dom.node_ref(root).has_class("z"));
        dom.remove_attribute(root, "class");
        assert_eq!(dom.node_ref(root).get_attr("class"), None);

        let child = dom.create_element(QualName::new("span"), vec![]);
        dom.append_child(root, child);
        assert_eq!(dom.node_ref(child).parent(), Some(root));
        assert_eq!(dom.node_ref(root).first_child(), Some(text));
        assert_eq!(dom.node_ref(text).next_sibling(), Some(comment));
        assert_eq!(dom.children(root), vec![text, comment, child]);
        assert_eq!(dom.child_elements(root), vec![child]);

        assert_eq!(dom.get_element_by_id("root"), Some(root));
        assert_eq!(dom.get_elements_by_tag_name(doc, "span"), vec![child]);
        dom.set_attribute(child, "class", "x y");
        assert_eq!(dom.get_elements_by_class_name(doc, "x"), vec![child]);

        assert!(dom.query_selector(root, "span").expect("query").is_some());
        assert!(
            dom.query_selector(root, ".missing")
                .expect("query")
                .is_none()
        );
        assert_eq!(
            dom.query_selector_all(doc, "div, span")
                .expect("query all")
                .len(),
            2
        );
        assert!(dom.matches_selector(child, "span").expect("matches"));
        assert!(!dom.matches_selector(child, "div").expect("matches"));

        assert_eq!(dom.text_content(root), "hello");
        dom.set_text_content(root, "replaced");
        assert_eq!(dom.text_content(root), "replaced");
        assert!(dom.serialize_html(root).contains("div"));
        assert!(dom.serialize_inner_html(root).contains("replaced"));

        let outer = dom.node_ref(root);
        assert_eq!(outer.node_type(), 1);
        assert!(outer.is_element());
        assert_eq!(outer.id(), root);

        let element = DomElement::new(&dom, root).expect("dom element");
        assert_eq!(element.node_id(), root);
        assert_eq!(element.local_name(), "div");
        assert_eq!(element.id(), Some("root"));
        assert!(!element.has_class("missing"));
        assert!(element.has_attribute("id"));
        assert_eq!(element.attr("id"), Some("root"));
        assert!(format!("{element:?}").contains("div"));
        assert!(DomElement::new(&dom, text).is_none());
        assert!(format!("{:?}", dom).contains("Dom"));
    }

    #[test]
    fn dom_mutation_reparent_remove_and_merge() {
        let mut dom = Dom::new();
        let doc = dom.document();
        let a = dom.create_element(QualName::new("div"), vec![]);
        let b = dom.create_element(QualName::new("section"), vec![]);
        let c = dom.create_element(QualName::new("p"), vec![]);
        dom.append_child(doc, a);
        dom.append_child(a, b);
        dom.append_child(a, c);

        dom.insert_before(a, c, b);
        assert_eq!(dom.children(a), vec![c, b]);

        dom.detach(c);
        assert_eq!(dom.node_ref(c).parent(), None);
        dom.append_child(b, c);
        assert_eq!(dom.node_ref(c).parent(), Some(b));

        dom.reparent_children(b, a);
        assert!(dom.children(a).contains(&c));
        assert_eq!(dom.node_ref(c).parent(), Some(a));
        assert!(dom.children(b).is_empty());
        dom.remove(c);
        assert!(!dom.children(a).contains(&c));

        let mut source = Dom::new();
        let source_root = source.create_element(QualName::new("article"), vec![]);
        let source_child = source.create_text("merged".to_string());
        source.append_child(source_root, source_child);
        let merged = dom.merge_subtree(&source, source_root);
        assert_eq!(dom.text_content(merged), "merged");
        assert_eq!(dom.node_type(merged), 1);
    }

    #[test]
    fn dom_inner_html_scripts_and_stylesheets() {
        let mut dom = Dom::new();
        let doc = dom.document();
        let html = dom.create_element(QualName::new("html"), vec![]);
        let head = dom.create_element(QualName::new("head"), vec![]);
        let body = dom.create_element(QualName::new("body"), vec![]);
        dom.append_child(doc, html);
        dom.append_child(html, head);
        dom.append_child(html, body);

        // Exercise the mutation path even when the parser produces no nodes.
        dom.set_inner_html(body, "<h1 id=\"h\">Title</h1>");

        let script = dom.create_element(QualName::new("script"), vec![]);
        let script_text = dom.create_text("globalThis.x=1".to_string());
        dom.append_child(script, script_text);
        dom.append_child(head, script);
        let scripts = dom.collect_inline_scripts();
        assert!(scripts.iter().any(|script| script.contains("globalThis.x")));

        let before = dom.len();
        dom.inject_stylesheets(&["body{margin:0}".to_string()]);
        assert!(dom.len() > before);
        assert!(dom.serialize_html(head).contains("script"));
    }
}
