//! Iframe support for hpx-browser.
//!
//! Each iframe with `srcdoc` or a same-process `src` gets its own DOM tree,
//! V8 isolate and event loop. The isolate runs on a dedicated OS thread
//! because rusty_v8 supports one entered isolate per thread; the parent talks
//! to it over a command channel.

use crate::dom::{Dom, NodeData, NodeId};
#[cfg(feature = "v8")]
use crate::net::RedirectPolicy;

/// Info about an iframe found in the DOM.
pub struct IframeInfo {
    pub node_id: NodeId,
    pub srcdoc: Option<String>,
    pub src: Option<String>,
}

#[cfg(feature = "v8")]
enum IframeCommand {
    Evaluate {
        js: String,
        respond: tokio::sync::oneshot::Sender<Result<String, String>>,
    },
    Shutdown,
}

/// A child iframe with its own DOM and V8 isolate.
#[cfg(feature = "v8")]
pub struct ChildIframe {
    pub node_id: NodeId,
    tx: tokio::sync::mpsc::Sender<IframeCommand>,
    thread: Option<std::thread::JoinHandle<()>>,
}

#[cfg(feature = "v8")]
impl ChildIframe {
    /// Create a child iframe from srcdoc HTML.
    pub async fn from_srcdoc(
        node_id: NodeId,
        html: &str,
        _profile: &crate::stealth::StealthProfile,
    ) -> Result<Self, crate::event_loop::EventLoopError> {
        let html = html.to_string();
        Self::spawn(node_id, move || async move {
            let dom = crate::html_parser::parse_html(&html);
            let scripts = dom.collect_inline_scripts();
            let mut runtime = crate::js_runtime::BrowserJsRuntime::new(dom)?;
            for script in scripts {
                let _ = runtime.execute_script(&script);
            }
            let mut event_loop = crate::event_loop::BrowserEventLoop::with_runtime(runtime);
            let _ = event_loop
                .run_until_idle(std::time::Duration::from_secs(5))
                .await;
            Ok(event_loop)
        })
        .await
    }

    /// Create a child iframe from already-fetched HTML at `url`.
    pub async fn from_html_at_url(
        node_id: NodeId,
        html: &str,
        url: &str,
        _profile: &crate::stealth::StealthProfile,
    ) -> Result<Self, crate::event_loop::EventLoopError> {
        let html = html.to_string();
        let url = url.to_string();
        Self::spawn(node_id, move || async move {
            let dom = crate::html_parser::parse_html(&html);
            let scripts = dom.collect_inline_scripts();
            let base = url::Url::parse(&url).ok();
            let mut runtime = crate::js_runtime::BrowserJsRuntime::with_base_url(dom, base)?;
            for script in scripts {
                let _ = runtime.execute_script(&script);
            }
            let mut event_loop = crate::event_loop::BrowserEventLoop::with_runtime(runtime);
            let _ = event_loop
                .run_until_idle(std::time::Duration::from_secs(10))
                .await;
            Ok(event_loop)
        })
        .await
    }

    /// Create a child iframe by fetching its `src` URL.
    pub async fn from_url(
        node_id: NodeId,
        url: &str,
        client: &crate::net::HttpClient,
        _stealth_profile: Option<&crate::stealth::StealthProfile>,
    ) -> Result<Self, crate::event_loop::EventLoopError> {
        let url = url.to_string();
        let client = client.clone();
        Self::spawn(node_id, move || async move {
            let resp = client
                .request("GET", &url, None, &[], RedirectPolicy::Manual)
                .await
                .map_err(|error| {
                    crate::event_loop::EventLoopError::Other(format!("iframe fetch error: {error}"))
                })?;
            if !resp.ok() {
                return Err(crate::event_loop::EventLoopError::Other(format!(
                    "iframe fetch {url} returned {}",
                    resp.status
                )));
            }
            let html = resp.text();
            let dom = crate::html_parser::parse_html(&html);
            let scripts = dom.collect_inline_scripts();
            let mut runtime = crate::js_runtime::BrowserJsRuntime::new(dom)?;
            for script in scripts {
                let _ = runtime.execute_script(&script);
            }
            let mut event_loop = crate::event_loop::BrowserEventLoop::with_runtime(runtime);
            let url_js = url.replace('\\', "\\\\").replace('\'', "\\'");
            let _ = event_loop.execute_script(&format!("location.href = '{url_js}';"));
            let _ = event_loop
                .run_until_idle(std::time::Duration::from_secs(10))
                .await;
            Ok(event_loop)
        })
        .await
    }

    async fn spawn<F, Fut>(
        node_id: NodeId,
        build: F,
    ) -> Result<Self, crate::event_loop::EventLoopError>
    where
        F: FnOnce() -> Fut + Send + 'static,
        Fut: std::future::Future<
                Output = Result<
                    crate::event_loop::BrowserEventLoop,
                    crate::event_loop::EventLoopError,
                >,
            > + 'static,
    {
        let (tx, mut rx) = tokio::sync::mpsc::channel::<IframeCommand>(16);
        let (ready_tx, ready_rx) = tokio::sync::oneshot::channel::<Result<(), String>>();
        let thread = std::thread::spawn(move || {
            let rt = match tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            {
                Ok(rt) => rt,
                Err(error) => {
                    let _ = ready_tx.send(Err(error.to_string()));
                    return;
                }
            };
            let local = tokio::task::LocalSet::new();
            rt.block_on(local.run_until(async move {
                let mut event_loop = match build().await {
                    Ok(event_loop) => {
                        let _ = ready_tx.send(Ok(()));
                        event_loop
                    }
                    Err(error) => {
                        let _ = ready_tx.send(Err(error.to_string()));
                        return;
                    }
                };
                while let Some(command) = rx.recv().await {
                    match command {
                        IframeCommand::Evaluate { js, respond } => {
                            let result = event_loop
                                .execute_script(&js)
                                .map_err(|error| error.to_string());
                            let _ = respond.send(result);
                        }
                        IframeCommand::Shutdown => break,
                    }
                }
            }));
        });

        match ready_rx.await {
            Ok(Ok(())) => Ok(Self {
                node_id,
                tx,
                thread: Some(thread),
            }),
            Ok(Err(error)) => Err(crate::event_loop::EventLoopError::Other(error)),
            Err(error) => Err(crate::event_loop::EventLoopError::Other(format!(
                "iframe worker exited before ready: {error}"
            ))),
        }
    }

    /// Evaluate JS in the child's V8 context.
    pub async fn evaluate(&self, js: &str) -> Result<String, crate::event_loop::EventLoopError> {
        let (respond, response) = tokio::sync::oneshot::channel();
        self.tx
            .send(IframeCommand::Evaluate {
                js: js.to_string(),
                respond,
            })
            .await
            .map_err(|error| {
                crate::event_loop::EventLoopError::Other(format!("iframe worker: {error}"))
            })?;
        match response.await {
            Ok(Ok(value)) => Ok(value),
            Ok(Err(error)) => Err(crate::event_loop::EventLoopError::Other(error)),
            Err(error) => Err(crate::event_loop::EventLoopError::Other(format!(
                "iframe response dropped: {error}"
            ))),
        }
    }

    /// Query the child's DOM for text content of a selector match.
    pub async fn query_text(&self, selector: &str) -> Option<String> {
        self.evaluate(&format!(
            r#"(() => {{ const el = document.querySelector("{}"); return el ? el.textContent : ""; }})()"#,
            selector.replace('"', "\\\"")
        ))
        .await
        .ok()
        .filter(|value| !value.is_empty())
    }
}

#[cfg(feature = "v8")]
impl Drop for ChildIframe {
    fn drop(&mut self) {
        let _ = self.tx.try_send(IframeCommand::Shutdown);
        let _ = self.thread.take();
    }
}

/// Find all `<iframe>` elements in the DOM.
pub fn find_iframes(dom: &Dom) -> Vec<IframeInfo> {
    let mut iframes = Vec::new();
    collect_iframes(dom, dom.document(), &mut iframes);
    iframes
}

fn collect_iframes(dom: &Dom, node_id: NodeId, iframes: &mut Vec<IframeInfo>) {
    let children = dom.children(node_id);
    for child_id in children {
        if let Some(node) = dom.get(child_id) {
            if let NodeData::Element(elem) = &node.data {
                if elem.name.local.eq_ignore_ascii_case("iframe") {
                    let srcdoc = elem
                        .attrs
                        .iter()
                        .find(|a| a.name.local == "srcdoc")
                        .map(|a| a.value.clone());
                    let src = elem
                        .attrs
                        .iter()
                        .find(|a| a.name.local == "src")
                        .map(|a| a.value.clone());
                    iframes.push(IframeInfo {
                        node_id: child_id,
                        srcdoc,
                        src,
                    });
                }
            }
        }
        collect_iframes(dom, child_id, iframes);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn find_iframes_collects_srcdoc_and_src() {
        let dom = crate::html_parser::parse_html(
            "<html><body><iframe srcdoc=\"<p>a</p>\"></iframe><div><iframe src=\"/b\"></iframe></div><iframe></iframe></body></html>",
        );
        let iframes = find_iframes(&dom);
        assert_eq!(iframes.len(), 3);
        assert!(
            iframes[0]
                .srcdoc
                .as_deref()
                .unwrap_or_default()
                .contains("<p>")
        );
        assert_eq!(iframes[1].src.as_deref(), Some("/b"));
        assert!(iframes[2].srcdoc.is_none());
        assert!(iframes[2].src.is_none());
    }

    #[cfg(feature = "v8")]
    #[tokio::test]
    async fn srcdoc_iframe_evaluates_and_queries_text() {
        let dom = crate::html_parser::parse_html("<html><body></body></html>");
        let node = dom.document();
        let iframe = ChildIframe::from_srcdoc(
            node,
            "<html><body><p id=\"p\">hello</p><script>globalThis.x = 3;</script></body></html>",
            &crate::stealth::StealthProfile::default(),
        )
        .await
        .expect("iframe");
        assert_eq!(iframe.evaluate("1 + 2").await.expect("eval"), "3");
        assert_eq!(iframe.evaluate("globalThis.x").await.expect("script"), "3");
        assert_eq!(iframe.query_text("#p").await.as_deref(), Some("hello"));
        assert!(iframe.query_text("#missing").await.is_none());
        assert!(iframe.evaluate("throw new Error('boom')").await.is_err());
    }

    #[cfg(feature = "v8")]
    #[tokio::test]
    async fn html_at_url_iframe_sets_base_url() {
        let dom = crate::html_parser::parse_html("<html><body></body></html>");
        let iframe = ChildIframe::from_html_at_url(
            dom.document(),
            "<html><body><script>globalThis.base = location.href;</script></body></html>",
            "https://example.com/dir/page.html",
            &crate::stealth::StealthProfile::default(),
        )
        .await
        .expect("iframe");
        let value = iframe.evaluate("globalThis.base").await.expect("base");
        assert!(value.contains("example.com"), "{value}");
    }

    #[cfg(feature = "v8")]
    #[tokio::test]
    async fn url_iframe_fetches_and_handles_status_errors() {
        use axum::{Router, routing::get};

        let app = Router::new()
            .route(
                "/ok",
                get(|| async { "<html><body><p id=\"p\">ok</p></body></html>" }),
            )
            .route(
                "/bad",
                get(|| async { (axum::http::StatusCode::NOT_FOUND, "no") }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("listener");
        let addr = listener.local_addr().expect("addr");
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        let client = crate::net::HttpClient::new(hpx::BrowserProfile::Chrome)
            .expect("client")
            .allow_private_network(true);
        let dom = crate::html_parser::parse_html("<html><body></body></html>");
        let iframe =
            ChildIframe::from_url(dom.document(), &format!("http://{addr}/ok"), &client, None)
                .await
                .expect("iframe");
        assert_eq!(iframe.query_text("#p").await.as_deref(), Some("ok"));

        let err = match ChildIframe::from_url(
            dom.document(),
            &format!("http://{addr}/bad"),
            &client,
            None,
        )
        .await
        {
            Ok(_) => panic!("expected status error"),
            Err(error) => error,
        };
        assert!(err.to_string().contains("404"), "{err}");
    }
}
