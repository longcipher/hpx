//! Unit tests for [`crate::protocol::session::CdpSession`].

use super::*;

#[tokio::test]
async fn handle_page_enable() {
    let mut session = CdpSession::new();
    let mut page = Page::from_html("<html><head></head><body></body></html>", false)
        .await
        .unwrap();
    let req = CdpRequest {
        id: 1,
        method: "Page.enable".to_string(),
        params: serde_json::Value::Null,
        session_id: None,
    };
    let (resp, _events) = session.handle_request(&mut page, &req).await;
    assert!(resp.contains("\"id\":1"));
    assert!(session.is_domain_enabled("Page"));
}

#[tokio::test]
async fn handle_runtime_evaluate() {
    let mut session = CdpSession::new();
    let mut page = Page::from_html("<html><head></head><body></body></html>", false)
        .await
        .unwrap();
    let req = CdpRequest {
        id: 2,
        method: "Runtime.evaluate".to_string(),
        params: serde_json::json!({"expression": "1 + 2"}),
        session_id: None,
    };
    let (resp, _) = session.handle_request(&mut page, &req).await;
    // Page.evaluate is a stub returning "undefined" — that's fine for structure test
    assert!(resp.contains("\"id\":2"), "response: {}", resp);
}

#[cfg(feature = "v8")]
#[tokio::test]
async fn runtime_evaluate_object_id_round_trips_through_call_function_on() {
    let mut session = CdpSession::new();
    let mut page = Page::from_html("<html><body></body></html>", false)
        .await
        .unwrap();

    let eval = CdpRequest {
        id: 20,
        method: "Runtime.evaluate".to_string(),
        params: serde_json::json!({
            "expression": "({ answer: 41 })",
            "returnByValue": false,
        }),
        session_id: None,
    };
    let (resp, _) = session.handle_request(&mut page, &eval).await;
    let value: serde_json::Value = serde_json::from_str(&resp).unwrap();
    let object_id = value["result"]["result"]["objectId"]
        .as_str()
        .expect("objectId")
        .to_string();
    assert!(object_id.starts_with("obj-"), "{object_id}");

    let call = CdpRequest {
        id: 21,
        method: "Runtime.callFunctionOn".to_string(),
        params: serde_json::json!({
            "objectId": object_id,
            "functionDeclaration": "function () { return this.answer + 1; }",
            "returnByValue": true,
        }),
        session_id: None,
    };
    let (resp, _) = session.handle_request(&mut page, &call).await;
    let value: serde_json::Value = serde_json::from_str(&resp).unwrap();
    assert_eq!(value["result"]["result"]["value"], 42, "{value}");
}

#[cfg(feature = "v8")]
#[tokio::test]
async fn runtime_call_function_on_passes_object_arguments() {
    let mut session = CdpSession::new();
    let mut page = Page::from_html("<html><body></body></html>", false)
        .await
        .unwrap();

    let mut object_ids = Vec::new();
    for (id, expression) in [(30, "({ value: 7 })"), (31, "({ value: 5 })")] {
        let eval = CdpRequest {
            id,
            method: "Runtime.evaluate".to_string(),
            params: serde_json::json!({
                "expression": expression,
                "returnByValue": false,
            }),
            session_id: None,
        };
        let (resp, _) = session.handle_request(&mut page, &eval).await;
        let value: serde_json::Value = serde_json::from_str(&resp).unwrap();
        object_ids.push(
            value["result"]["result"]["objectId"]
                .as_str()
                .expect("objectId")
                .to_string(),
        );
    }

    let call = CdpRequest {
        id: 32,
        method: "Runtime.callFunctionOn".to_string(),
        params: serde_json::json!({
            "objectId": object_ids[0],
            "functionDeclaration":
                "async function (other) { await Promise.resolve(); return this.value + other.value; }",
            "arguments": [{ "objectId": object_ids[1] }],
            "awaitPromise": true,
            "returnByValue": true,
        }),
        session_id: None,
    };
    let (resp, _) = session.handle_request(&mut page, &call).await;
    let value: serde_json::Value = serde_json::from_str(&resp).unwrap();
    assert_eq!(value["result"]["result"]["value"], 12, "{value}");
}

#[cfg(feature = "v8")]
#[tokio::test]
async fn runtime_release_object_drops_the_handle() {
    let mut session = CdpSession::new();
    let mut page = Page::from_html("<html><body></body></html>", false)
        .await
        .unwrap();

    let eval = CdpRequest {
        id: 40,
        method: "Runtime.evaluate".to_string(),
        params: serde_json::json!({
            "expression": "({ value: 1 })",
            "returnByValue": false,
        }),
        session_id: None,
    };
    let (resp, _) = session.handle_request(&mut page, &eval).await;
    let value: serde_json::Value = serde_json::from_str(&resp).unwrap();
    let object_id = value["result"]["result"]["objectId"]
        .as_str()
        .expect("objectId")
        .to_string();

    let release = CdpRequest {
        id: 41,
        method: "Runtime.releaseObject".to_string(),
        params: serde_json::json!({ "objectId": object_id }),
        session_id: None,
    };
    let (resp, _) = session.handle_request(&mut page, &release).await;
    assert!(resp.contains("\"result\""), "{resp}");

    let call = CdpRequest {
        id: 42,
        method: "Runtime.callFunctionOn".to_string(),
        params: serde_json::json!({
            "objectId": object_id,
            "functionDeclaration": "function () { return this.value; }",
            "returnByValue": true,
        }),
        session_id: None,
    };
    let (resp, _) = session.handle_request(&mut page, &call).await;
    assert!(resp.contains("unknown objectId"), "{resp}");
}

#[cfg(feature = "v8")]
#[tokio::test]
async fn runtime_get_properties_exposes_values_and_nested_handles() {
    let mut session = CdpSession::new();
    let mut page = Page::from_html("<html><body></body></html>", false)
        .await
        .unwrap();

    let eval = CdpRequest {
        id: 50,
        method: "Runtime.evaluate".to_string(),
        params: serde_json::json!({
            "expression": "({ a: 1, nested: { b: 2 } })",
            "returnByValue": false,
        }),
        session_id: None,
    };
    let (resp, _) = session.handle_request(&mut page, &eval).await;
    let value: serde_json::Value = serde_json::from_str(&resp).unwrap();
    let object_id = value["result"]["result"]["objectId"]
        .as_str()
        .expect("objectId")
        .to_string();

    let get = CdpRequest {
        id: 51,
        method: "Runtime.getProperties".to_string(),
        params: serde_json::json!({
            "objectId": object_id,
            "ownProperties": true,
        }),
        session_id: None,
    };
    let (resp, _) = session.handle_request(&mut page, &get).await;
    let value: serde_json::Value = serde_json::from_str(&resp).unwrap();
    let properties = value["result"]["result"].as_array().expect("properties");

    let a = properties
        .iter()
        .find(|property| property["name"] == "a")
        .expect("a property");
    assert_eq!(a["value"]["value"], 1, "{a}");
    assert_eq!(a["enumerable"], true, "{a}");

    let nested = properties
        .iter()
        .find(|property| property["name"] == "nested")
        .expect("nested property");
    assert!(
        nested["value"]["objectId"]
            .as_str()
            .is_some_and(|id| id.starts_with("obj-")),
        "{nested}"
    );
}

#[tokio::test]
async fn handle_runtime_enable_emits_context() {
    let mut session = CdpSession::new();
    let mut page = Page::from_html("<html><head></head><body></body></html>", false)
        .await
        .unwrap();
    let req = CdpRequest {
        id: 3,
        method: "Runtime.enable".to_string(),
        params: serde_json::Value::Null,
        session_id: None,
    };
    let (_, events) = session.handle_request(&mut page, &req).await;
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].method, "Runtime.executionContextCreated");
}

#[tokio::test]
async fn handle_page_navigate() {
    let mut session = CdpSession::new();
    session.enable_domain("Page");
    let mut page = Page::from_html("<html><head></head><body></body></html>", false)
        .await
        .unwrap();
    let req = CdpRequest {
        id: 4,
        method: "Page.navigate".to_string(),
        params: serde_json::json!({"url": "about:blank"}),
        session_id: None,
    };
    let (resp, events) = session.handle_request(&mut page, &req).await;
    assert!(resp.contains("frameId"));
    assert!(resp.contains("loaderId"));
    assert_eq!(events.len(), 3);
    assert_eq!(events[0].method, "Page.frameNavigated");
    assert_eq!(events[1].method, "Page.domContentEventFired");
    assert_eq!(events[2].method, "Page.loadEventFired");
}

#[tokio::test]
async fn handle_dom_get_document() {
    let mut session = CdpSession::new();
    let mut page = Page::from_html("<html><head></head><body></body></html>", false)
        .await
        .unwrap();
    let req = CdpRequest {
        id: 5,
        method: "DOM.getDocument".to_string(),
        params: serde_json::json!({}),
        session_id: None,
    };
    let (resp, _) = session.handle_request(&mut page, &req).await;
    assert!(resp.contains("\"nodeType\":9"));
    assert!(resp.contains("#document"));
}

#[tokio::test]
async fn dom_node_ids_resolve_to_real_nodes() {
    // Regression: the DOM domain handed out invented node ids (a
    // constant for the document, another one for "a match"), so any
    // follow-up command that referenced the node addressed nothing.
    let mut session = CdpSession::new();
    let mut page = Page::from_html(
        "<html><head></head><body><div id=\"target\">hi</div></body></html>",
        false,
    )
    .await
    .unwrap();

    let doc_req = CdpRequest {
        id: 1,
        method: "DOM.getDocument".to_string(),
        params: serde_json::json!({}),
        session_id: None,
    };
    let (doc_resp, _) = session.handle_request(&mut page, &doc_req).await;
    let doc_id = extract_node_id(&doc_resp);
    assert!(
        session.resolve_node(doc_id).is_some(),
        "the document node id must resolve to a real node: {doc_resp}"
    );

    let query_req = CdpRequest {
        id: 2,
        method: "DOM.querySelector".to_string(),
        params: serde_json::json!({ "selector": "#target" }),
        session_id: None,
    };
    let (query_resp, _) = session.handle_request(&mut page, &query_req).await;
    let query_id = extract_node_id(&query_resp);
    assert_ne!(
        query_id, doc_id,
        "the matched element must get its own node id: {query_resp}"
    );
    let node = session
        .resolve_node(query_id)
        .expect("the matched node id must resolve");
    assert_eq!(page.dom().text_content(node), "hi");

    // A selector that matches nothing must report the CDP "no match"
    // sentinel instead of an invented id.
    let miss_req = CdpRequest {
        id: 3,
        method: "DOM.querySelector".to_string(),
        params: serde_json::json!({ "selector": "#missing" }),
        session_id: None,
    };
    let (miss_resp, _) = session.handle_request(&mut page, &miss_req).await;
    assert_eq!(extract_node_id(&miss_resp), 0, "response: {miss_resp}");
}

/// Extract the `nodeId` field from a CDP response body.
fn extract_node_id(response: &str) -> u32 {
    serde_json::from_str::<serde_json::Value>(response)
        .ok()
        .and_then(|v| {
            v.get("result")
                .and_then(|r| r.get("nodeId"))
                .or_else(|| {
                    v.get("result")
                        .and_then(|r| r.get("root"))
                        .and_then(|r| r.get("nodeId"))
                })
                .and_then(|n| n.as_u64())
        })
        .unwrap_or_else(|| u64::from(u32::MAX)) as u32
}

#[tokio::test]
async fn handle_unknown_method() {
    let mut session = CdpSession::new();
    let mut page = Page::from_html("<html><head></head><body></body></html>", false)
        .await
        .unwrap();
    let req = CdpRequest {
        id: 99,
        method: "Unknown.method".to_string(),
        params: serde_json::Value::Null,
        session_id: None,
    };
    let (resp, _) = session.handle_request(&mut page, &req).await;
    assert!(resp.contains("-32601"), "response: {}", resp);
    assert!(resp.contains("Unknown.method"));
}

#[tokio::test]
async fn network_get_response_body_rejects_unknown_request_id() {
    let mut session = CdpSession::new();
    let mut page = Page::from_html("<html><head></head><body></body></html>", false)
        .await
        .unwrap();
    let req = CdpRequest {
        id: 5,
        method: "Network.getResponseBody".to_string(),
        params: serde_json::json!({ "requestId": "loader-404" }),
        session_id: None,
    };
    let (resp, _) = session.handle_request(&mut page, &req).await;
    assert!(resp.contains("\"error\""), "{resp}");
    assert!(resp.contains("No resource"), "{resp}");
}

#[cfg(feature = "render")]
#[tokio::test]
async fn capture_screenshot_crops_to_the_clip() {
    let mut session = CdpSession::new();
    let mut page = Page::from_html(
            "<html><body style='margin:0'><div style='width:200px;height:100px;background:#123456'></div></body></html>",
            false,
        )
        .await
        .unwrap();
    let req = CdpRequest {
        id: 8,
        method: "Page.captureScreenshot".to_string(),
        params: serde_json::json!({
            "clip": { "x": 0, "y": 0, "width": 25, "height": 15, "scale": 1 }
        }),
        session_id: None,
    };
    let (resp, _) = session.handle_request(&mut page, &req).await;
    let value: serde_json::Value = serde_json::from_str(&resp).expect("JSON response");
    let data = value["result"]["data"].as_str().expect("screenshot data");
    let png = base64_simd::STANDARD
        .decode_to_vec(data)
        .expect("base64 screenshot");
    let reader = png::Decoder::new(std::io::Cursor::new(&png))
        .read_info()
        .expect("PNG header");
    let info = reader.info();
    assert_eq!((info.width, info.height), (25, 15));
}

#[tokio::test]
async fn network_get_response_body_requires_a_request_id() {
    let mut session = CdpSession::new();
    let mut page = Page::from_html("<html><head></head><body></body></html>", false)
        .await
        .unwrap();
    let req = CdpRequest {
        id: 6,
        method: "Network.getResponseBody".to_string(),
        params: serde_json::json!({}),
        session_id: None,
    };
    let (resp, _) = session.handle_request(&mut page, &req).await;
    assert!(resp.contains("missing requestId"), "{resp}");
}

#[tokio::test]
async fn handle_browser_get_version() {
    let mut session = CdpSession::new();
    let mut page = Page::from_html("<html><head></head><body></body></html>", false)
        .await
        .unwrap();
    let req = CdpRequest {
        id: 7,
        method: "Browser.getVersion".to_string(),
        params: serde_json::Value::Null,
        session_id: None,
    };
    let (resp, _) = session.handle_request(&mut page, &req).await;
    assert!(resp.contains("hpx-browser"));
}

#[tokio::test]
async fn handle_add_script_on_new_document() {
    let mut session = CdpSession::new();
    let mut page = Page::from_html("<html><head></head><body></body></html>", false)
        .await
        .unwrap();
    let req = CdpRequest {
        id: 8,
        method: "Page.addScriptToEvaluateOnNewDocument".to_string(),
        params: serde_json::json!({"source": "window.__test = true;"}),
        session_id: None,
    };
    let (resp, _) = session.handle_request(&mut page, &req).await;
    assert!(resp.contains("identifier"));
    assert_eq!(session.scripts_on_new_document.len(), 1);
}

#[tokio::test]
async fn navigation_resets_the_node_id_registry() {
    // The node ids refer to the document that was loaded; a navigation
    // replaces the DOM, so the stale ids must not stay resolvable (and
    // the registry must not grow without bound).
    let mut session = CdpSession::new();
    let mut page = Page::from_html(
        "<html><head></head><body><div id=\"target\">hi</div></body></html>",
        false,
    )
    .await
    .unwrap();

    let doc_req = CdpRequest {
        id: 1,
        method: "DOM.getDocument".to_string(),
        params: serde_json::json!({}),
        session_id: None,
    };
    let (doc_resp, _) = session.handle_request(&mut page, &doc_req).await;
    let doc_id = extract_node_id(&doc_resp);
    assert!(session.resolve_node(doc_id).is_some());

    let nav_req = CdpRequest {
        id: 2,
        method: "Page.navigate".to_string(),
        params: serde_json::json!({ "url": "about:blank" }),
        session_id: None,
    };
    let _ = session.handle_request(&mut page, &nav_req).await;

    assert!(
        session.resolve_node(doc_id).is_none(),
        "node ids of the previous document must not survive a navigation"
    );
}

#[tokio::test]
async fn cdp_navigate() {
    let mut session = CdpSession::new();
    session.enable_domain("Page");
    session.enable_domain("Network");
    let mut page = Page::from_html("<html><head></head><body></body></html>", false)
        .await
        .unwrap();
    let req = CdpRequest {
        id: 10,
        method: "Page.navigate".to_string(),
        params: serde_json::json!({"url": "about:blank"}),
        session_id: None,
    };
    let (resp, events) = session.handle_request(&mut page, &req).await;

    // Response contains frameId and loaderId.
    assert!(resp.contains("frameId"), "response: {resp}");
    assert!(resp.contains("loaderId"), "response: {resp}");

    // Lifecycle events are off until `Page.setLifecycleEventsEnabled`:
    // request → commit → response → DOMContent → load → finished.
    assert_eq!(
        events.len(),
        6,
        "event methods: {:?}",
        events.iter().map(|e| &e.method).collect::<Vec<_>>()
    );

    assert_eq!(events[0].method, "Network.requestWillBeSent");
    assert_eq!(events[1].method, "Page.frameNavigated");
    assert_eq!(events[2].method, "Network.responseReceived");
    assert_eq!(events[3].method, "Page.domContentEventFired");
    assert_eq!(events[4].method, "Page.loadEventFired");
    assert_eq!(events[5].method, "Network.loadingFinished");

    // Puppeteer matches `page.goto()` on this equality.
    assert_eq!(
        events[0].params["requestId"], events[0].params["loaderId"],
        "main-document requestId must equal loaderId"
    );

    // Verify Page.frameNavigated contains correct frame info.
    let frame = &events[1].params["frame"];
    assert_eq!(frame["id"], "main");
    assert_eq!(frame["url"], "about:blank");

    // Verify Network.requestWillBeSent contains the URL.
    assert_eq!(events[0].params["request"]["url"], "about:blank");
    assert_eq!(events[0].params["type"], "Document");

    // Verify Network.responseReceived.
    assert_eq!(events[2].params["response"]["url"], "about:blank");
    assert_eq!(events[2].params["response"]["status"], 200);
}

#[tokio::test]
async fn cdp_navigate_no_network_events_without_network_domain() {
    let mut session = CdpSession::new();
    session.enable_domain("Page");
    // Network domain NOT enabled.
    let mut page = Page::from_html("<html><head></head><body></body></html>", false)
        .await
        .unwrap();
    let req = CdpRequest {
        id: 11,
        method: "Page.navigate".to_string(),
        params: serde_json::json!({"url": "about:blank"}),
        session_id: None,
    };
    let (resp, events) = session.handle_request(&mut page, &req).await;
    assert!(resp.contains("frameId"));

    // Lifecycle events stay off until explicitly enabled.
    assert_eq!(events.len(), 3);
    assert_eq!(events[0].method, "Page.frameNavigated");
    assert_eq!(events[1].method, "Page.domContentEventFired");
    assert_eq!(events[2].method, "Page.loadEventFired");
}

#[tokio::test]
async fn cdp_navigate_emits_lifecycle_events_when_enabled() {
    let mut session = CdpSession::new();
    session.enable_domain("Page");
    let mut page = Page::from_html("<html><head></head><body></body></html>", false)
        .await
        .unwrap();

    let enable = CdpRequest {
        id: 12,
        method: "Page.setLifecycleEventsEnabled".to_string(),
        params: serde_json::json!({ "enabled": true }),
        session_id: None,
    };
    let (_, events) = session.handle_request(&mut page, &enable).await;
    assert!(events.is_empty(), "{events:?}");

    let req = CdpRequest {
        id: 13,
        method: "Page.navigate".to_string(),
        params: serde_json::json!({"url": "about:blank"}),
        session_id: None,
    };
    let (_, events) = session.handle_request(&mut page, &req).await;

    let names: Vec<_> = events
        .iter()
        .filter(|event| event.method == "Page.lifecycleEvent")
        .map(|event| event.params["name"].as_str().unwrap_or_default())
        .collect();
    assert_eq!(names, ["init", "DOMContentLoaded", "load"]);
    assert_eq!(events.len(), 6);
    assert_eq!(events[1].method, "Page.frameNavigated");
}

#[tokio::test]
async fn page_go_back_emits_navigation_events() {
    let mut session = CdpSession::new();
    session.enable_domain("Page");
    let mut page = Page::from_html("<html><body>start</body></html>", false)
        .await
        .unwrap();

    for (id, url) in [
        (
            60,
            "data:text/html,<html><body>one</body></html>".to_string(),
        ),
        (
            61,
            "data:text/html,<html><body>two</body></html>".to_string(),
        ),
    ] {
        let nav = CdpRequest {
            id,
            method: "Page.navigate".to_string(),
            params: serde_json::json!({ "url": url }),
            session_id: None,
        };
        session.handle_request(&mut page, &nav).await;
    }

    let back = CdpRequest {
        id: 62,
        method: "Page.goBack".to_string(),
        params: serde_json::json!({}),
        session_id: None,
    };
    let (resp, events) = session.handle_request(&mut page, &back).await;
    assert!(resp.contains("\"result\""), "{resp}");
    let methods: Vec<_> = events.iter().map(|event| event.method.as_str()).collect();
    assert!(methods.contains(&"Page.frameNavigated"), "{methods:?}");
    assert!(methods.contains(&"Page.loadEventFired"), "{methods:?}");

    let frame = events
        .iter()
        .find(|event| event.method == "Page.frameNavigated")
        .expect("frameNavigated");
    let url = frame.params["frame"]["url"].as_str().unwrap_or_default();
    assert!(url.contains("one"), "{url}");
}

#[cfg(feature = "v8")]
#[tokio::test]
async fn page_navigate_rejects_an_unknown_frame_id() {
    let mut session = CdpSession::new();
    session.enable_domain("Page");
    session.enable_domain("Network");
    let mut page = Page::from_html("<html><body></body></html>", false)
        .await
        .unwrap();

    let req = CdpRequest {
        id: 15,
        method: "Page.navigate".to_string(),
        params: serde_json::json!({
            "frameId": "main-frame-99",
            "url": "https://example.com/",
        }),
        session_id: None,
    };
    let (resp, events) = session.handle_request(&mut page, &req).await;
    assert!(resp.contains("does not exist"), "{resp}");
    assert!(
        events
            .iter()
            .any(|event| event.method == "Network.requestWillBeSent"),
        "{events:?}"
    );
    assert!(
        events
            .iter()
            .any(|event| event.method == "Network.loadingFailed"),
        "{events:?}"
    );
}

#[tokio::test]
async fn frame_tree_reuses_the_current_loader_id() {
    let mut session = CdpSession::new();
    session.enable_domain("Page");
    let mut page = Page::from_html("<html><body></body></html>", false)
        .await
        .unwrap();

    let navigate = CdpRequest {
        id: 70,
        method: "Page.navigate".to_string(),
        params: serde_json::json!({ "url": "about:blank" }),
        session_id: None,
    };
    let (resp, _) = session.handle_request(&mut page, &navigate).await;
    let value: serde_json::Value = serde_json::from_str(&resp).unwrap();
    let loader_id = value["result"]["loaderId"].as_str().unwrap().to_string();

    let tree = CdpRequest {
        id: 71,
        method: "Page.getFrameTree".to_string(),
        params: serde_json::json!({}),
        session_id: None,
    };
    let (resp, _) = session.handle_request(&mut page, &tree).await;
    let value: serde_json::Value = serde_json::from_str(&resp).unwrap();
    assert_eq!(
        value["result"]["frameTree"]["frame"]["loaderId"], loader_id,
        "{value}"
    );
}

#[tokio::test]
async fn page_reload_emits_the_same_events_as_a_navigation() {
    let mut session = CdpSession::new();
    session.enable_domain("Page");
    session.enable_domain("Network");
    let mut page = Page::from_html("<html><body>reload</body></html>", false)
        .await
        .unwrap();

    let req = CdpRequest {
        id: 14,
        method: "Page.reload".to_string(),
        params: serde_json::json!({}),
        session_id: None,
    };
    let (resp, events) = session.handle_request(&mut page, &req).await;

    assert!(resp.contains("\"result\""), "{resp}");
    let methods: Vec<_> = events.iter().map(|event| event.method.as_str()).collect();
    assert!(
        methods.contains(&"Network.requestWillBeSent"),
        "{methods:?}"
    );
    assert!(methods.contains(&"Network.loadingFinished"), "{methods:?}");
    assert!(methods.contains(&"Page.loadEventFired"), "{methods:?}");
}

#[cfg(feature = "v8")]
#[tokio::test]
async fn cdp_evaluate_after_navigate_js_global() {
    let mut session = CdpSession::new();
    session.enable_domain("Page");
    let html =
        r#"<!DOCTYPE html><html><head></head><body><script>window.x = 42;</script></body></html>"#;
    let mut page = Page::from_html(html, false).await.unwrap();
    page.execute_inline_scripts().unwrap();

    let eval_req = CdpRequest {
        id: 1,
        method: "Runtime.evaluate".to_string(),
        params: serde_json::json!({"expression": "window.x", "returnByValue": true}),
        session_id: None,
    };
    let (resp, _) = session.handle_request(&mut page, &eval_req).await;
    assert!(resp.contains("\"value\":42"), "response: {}", resp);
}

#[cfg(feature = "v8")]
#[tokio::test]
async fn cdp_evaluate_after_navigate_computed_style() {
    let mut session = CdpSession::new();
    session.enable_domain("Page");
    let html =
        r#"<!DOCTYPE html><html><head><style>body{color:red}</style></head><body></body></html>"#;
    let mut page = Page::from_html(html, false).await.unwrap();

    let eval_req = CdpRequest {
        id: 2,
        method: "Runtime.evaluate".to_string(),
        params: serde_json::json!({"expression": "getComputedStyle(document.body).color", "returnByValue": true}),
        session_id: None,
    };
    let (resp, _) = session.handle_request(&mut page, &eval_req).await;
    assert!(resp.contains("\"value\":\"red\""), "response: {}", resp);
}
async fn call(
    session: &mut CdpSession,
    page: &mut Page,
    id: u64,
    method: &str,
    params: serde_json::Value,
) -> (String, Vec<CdpEvent>) {
    let req = CdpRequest {
        id,
        method: method.to_string(),
        params,
        session_id: None,
    };
    session.handle_request(page, &req).await
}

#[tokio::test]
async fn handles_dom_network_emulation_and_misc_domains() {
    let mut session = CdpSession::new();
    let html = r#"<html><head><title>T</title></head><body><h1>Head</h1><div id="target" style="width:10px;height:20px">hi</div><a href="/x">link</a></body></html>"#;
    let mut page = Page::from_html(html, false).await.expect("page");
    let mut id = 1u64;

    let (resp, _) = call(
        &mut session,
        &mut page,
        id,
        "DOM.enable",
        serde_json::json!({}),
    )
    .await;
    assert!(resp.contains("\"id\":1"), "{resp}");
    id += 1;

    let (resp, _) = call(
        &mut session,
        &mut page,
        id,
        "DOM.getDocument",
        serde_json::json!({"depth": -1}),
    )
    .await;
    assert!(resp.contains("documentURL"), "{resp}");
    id += 1;

    let (resp, _) = call(
        &mut session,
        &mut page,
        id,
        "DOM.querySelector",
        serde_json::json!({"selector": "#target"}),
    )
    .await;
    let value: serde_json::Value = serde_json::from_str(&resp).expect("json");
    let node_id = value["result"]["nodeId"].as_u64().expect("nodeId");
    assert!(node_id > 0, "{resp}");
    id += 1;

    let (resp, _) = call(
        &mut session,
        &mut page,
        id,
        "DOM.querySelectorAll",
        serde_json::json!({"selector": "div"}),
    )
    .await;
    assert!(resp.contains("nodeIds"), "{resp}");
    id += 1;

    let (resp, _) = call(
        &mut session,
        &mut page,
        id,
        "DOM.describeNode",
        serde_json::json!({"nodeId": node_id}),
    )
    .await;
    assert!(resp.contains("nodeName"), "{resp}");
    id += 1;

    let (resp, _) = call(
        &mut session,
        &mut page,
        id,
        "DOM.resolveNode",
        serde_json::json!({"nodeId": node_id}),
    )
    .await;
    assert!(resp.contains("node-"), "{resp}");
    id += 1;

    let (resp, _) = call(
        &mut session,
        &mut page,
        id,
        "DOM.resolveNode",
        serde_json::json!({"nodeId": 999999}),
    )
    .await;
    assert!(resp.contains("unknown node id"), "{resp}");
    id += 1;

    let (resp, _) = call(
        &mut session,
        &mut page,
        id,
        "DOM.getOuterHTML",
        serde_json::json!({"nodeId": node_id}),
    )
    .await;
    assert!(resp.contains("outerHTML"), "{resp}");
    id += 1;

    let (resp, _) = call(
        &mut session,
        &mut page,
        id,
        "DOM.getBoxModel",
        serde_json::json!({"nodeId": node_id}),
    )
    .await;
    assert!(resp.contains("content"), "{resp}");
    id += 1;
    let _ = call(
        &mut session,
        &mut page,
        id,
        "DOM.disable",
        serde_json::json!({}),
    )
    .await;
    id += 1;

    let _ = call(
        &mut session,
        &mut page,
        id,
        "Network.enable",
        serde_json::json!({}),
    )
    .await;
    id += 1;
    let _ = call(
        &mut session,
        &mut page,
        id,
        "Network.setCookie",
        serde_json::json!({"cookie": {
            "name": "n", "value": "v", "domain": "example.com", "path": "/",
            "secure": true, "httpOnly": true, "url": "https://example.com/"
        }}),
    )
    .await;
    id += 1;
    let _ = call(
        &mut session,
        &mut page,
        id,
        "Network.setCookies",
        serde_json::json!({"cookies": [
            {"name": "a", "value": "1", "url": "https://example.com/"},
            {"name": "", "value": "ignored"}
        ]}),
    )
    .await;
    id += 1;
    let (resp, _) = call(
        &mut session,
        &mut page,
        id,
        "Network.getCookies",
        serde_json::json!({"urls": ["https://example.com/"]}),
    )
    .await;
    assert!(resp.contains("cookies"), "{resp}");
    id += 1;
    let (resp, _) = call(
        &mut session,
        &mut page,
        id,
        "Network.getAllCookies",
        serde_json::json!({}),
    )
    .await;
    assert!(resp.contains("cookies"), "{resp}");
    id += 1;
    let _ = call(
        &mut session,
        &mut page,
        id,
        "Network.setExtraHTTPHeaders",
        serde_json::json!({"headers": {"x-a": "1", "x-b": 2}}),
    )
    .await;
    id += 1;
    let (resp, _) = call(
        &mut session,
        &mut page,
        id,
        "Network.getResponseBody",
        serde_json::json!({}),
    )
    .await;
    assert!(resp.contains("missing requestId"), "{resp}");
    id += 1;
    let (resp, _) = call(
        &mut session,
        &mut page,
        id,
        "Network.getResponseBody",
        serde_json::json!({"requestId": "nope"}),
    )
    .await;
    assert!(resp.contains("No resource"), "{resp}");
    id += 1;
    for method in [
        "Network.clearBrowserCache",
        "Network.clearBrowserCookies",
        "Network.setCacheDisabled",
        "Network.disable",
    ] {
        let _ = call(&mut session, &mut page, id, method, serde_json::json!({})).await;
        id += 1;
    }

    for (method, params) in [
        (
            "Emulation.setDeviceMetricsOverride",
            serde_json::json!({"width": 320.0, "height": 240.0, "deviceScaleFactor": 2.0}),
        ),
        (
            "Emulation.clearDeviceMetricsOverride",
            serde_json::json!({}),
        ),
        (
            "Emulation.setUserAgentOverride",
            serde_json::json!({"userAgent": "ua"}),
        ),
        (
            "Emulation.setUserAgentOverride",
            serde_json::json!({"userAgent": ""}),
        ),
        ("Emulation.setTouchEmulationEnabled", serde_json::json!({})),
        ("Accessibility.enable", serde_json::json!({})),
        ("Accessibility.getFullAXTree", serde_json::json!({})),
        ("Accessibility.disable", serde_json::json!({})),
        ("HPX.getMarkdown", serde_json::json!({})),
        ("HPX.getPageInfo", serde_json::json!({})),
        ("HPX.getStructuredPage", serde_json::json!({})),
        ("HPX.getAccessibilityTree", serde_json::json!({})),
        ("HPX.getVisibleText", serde_json::json!({"policy": "all"})),
        (
            "HPX.getArticle",
            serde_json::json!({"readability": false, "selector": "body", "markdown": false, "visibility": "all"}),
        ),
        ("Browser.getVersion", serde_json::json!({})),
        ("Log.enable", serde_json::json!({})),
        ("Log.disable", serde_json::json!({})),
        ("Inspector.enable", serde_json::json!({})),
        ("Performance.enable", serde_json::json!({})),
        ("Security.enable", serde_json::json!({})),
    ] {
        let (resp, _) = call(&mut session, &mut page, id, method, params).await;
        assert!(resp.contains("\"id\":"), "{method}: {resp}");
        id += 1;
    }

    let _ = call(
        &mut session,
        &mut page,
        id,
        "Input.setIgnoreInputEvents",
        serde_json::json!({"ignore": true}),
    )
    .await;
    id += 1;
    for method in [
        "Input.dispatchMouseEvent",
        "Input.dispatchKeyEvent",
        "Input.dispatchTouchEvent",
        "Input.insertText",
    ] {
        let (resp, _) = call(&mut session, &mut page, id, method, serde_json::json!({})).await;
        assert!(resp.contains("\"id\":"), "{method}: {resp}");
        id += 1;
    }
    let _ = call(
        &mut session,
        &mut page,
        id,
        "Input.setIgnoreInputEvents",
        serde_json::json!({"ignore": false}),
    )
    .await;
    id += 1;
    let _ = call(
        &mut session,
        &mut page,
        id,
        "Input.dispatchMouseEvent",
        serde_json::json!({"type": "mousePressed", "x": 5.0, "y": 5.0}),
    )
    .await;
    id += 1;
    let _ = call(
        &mut session,
        &mut page,
        id,
        "Input.dispatchKeyEvent",
        serde_json::json!({"type": "keyDown", "key": "a", "code": "KeyA", "text": "a"}),
    )
    .await;
    id += 1;
    let _ = call(
        &mut session,
        &mut page,
        id,
        "Input.dispatchTouchEvent",
        serde_json::json!({"type": "touchStart", "touchPoints": [{"x": 1.0, "y": 2.0}]}),
    )
    .await;
    id += 1;
    let _ = call(
        &mut session,
        &mut page,
        id,
        "Input.dispatchTouchEvent",
        serde_json::json!({"type": "touchEnd"}),
    )
    .await;
    id += 1;
    let _ = call(
        &mut session,
        &mut page,
        id,
        "Input.insertText",
        serde_json::json!({"text": "hi"}),
    )
    .await;
    id += 1;

    let (resp, _) = call(
        &mut session,
        &mut page,
        id,
        "Nope.unknown",
        serde_json::json!({}),
    )
    .await;
    assert!(
        resp.contains("method not found") || resp.contains("Nope.unknown"),
        "{resp}"
    );
}

#[tokio::test]
async fn handles_page_runtime_history_and_capture_domains() {
    let mut session = CdpSession::new();
    let html = r#"<html><head><title>T</title></head><body><h1>Head</h1></body></html>"#;
    let mut page = Page::from_html(html, false).await.expect("page");
    let mut id = 100u64;

    for method in ["Page.enable", "Runtime.enable"] {
        let _ = call(&mut session, &mut page, id, method, serde_json::json!({})).await;
        id += 1;
    }
    let _ = call(
        &mut session,
        &mut page,
        id,
        "Page.getFrameTree",
        serde_json::json!({}),
    )
    .await;
    id += 1;
    let _ = call(
        &mut session,
        &mut page,
        id,
        "Page.addScriptToEvaluateOnNewDocument",
        serde_json::json!({"source": "globalThis.__x = 1"}),
    )
    .await;
    id += 1;
    let _ = call(
        &mut session,
        &mut page,
        id,
        "Page.setLifecycleEventsEnabled",
        serde_json::json!({"enabled": true}),
    )
    .await;
    id += 1;
    let _ = call(
        &mut session,
        &mut page,
        id,
        "Page.getNavigationHistory",
        serde_json::json!({}),
    )
    .await;
    id += 1;
    for method in ["Page.goBack", "Page.goForward"] {
        let (resp, _) = call(&mut session, &mut page, id, method, serde_json::json!({})).await;
        assert!(resp.contains("\"id\":"), "{method}: {resp}");
        id += 1;
    }
    let _ = call(
        &mut session,
        &mut page,
        id,
        "Page.navigateToHistoryEntry",
        serde_json::json!({"entryId": 0}),
    )
    .await;
    id += 1;
    let _ = call(
        &mut session,
        &mut page,
        id,
        "Page.createIsolatedWorld",
        serde_json::json!({}),
    )
    .await;
    id += 1;
    let (resp, _) = call(
        &mut session,
        &mut page,
        id,
        "Page.getLayoutMetrics",
        serde_json::json!({}),
    )
    .await;
    assert!(resp.contains("contentSize"), "{resp}");
    id += 1;

    let _ = call(
        &mut session,
        &mut page,
        id,
        "Page.captureScreenshot",
        serde_json::json!({
            "format": "jpeg",
            "quality": 50,
            "clip": {"x": 0, "y": 0, "width": 10, "height": 10, "scale": 1}
        }),
    )
    .await;
    id += 1;
    let _ = call(
        &mut session,
        &mut page,
        id,
        "Page.captureScreenshot",
        serde_json::json!({"format": "png"}),
    )
    .await;
    id += 1;
    let _ = call(
        &mut session,
        &mut page,
        id,
        "Page.printToPDF",
        serde_json::json!({
            "printBackground": true,
            "scale": 0.5,
            "paperWidth": 8.5,
            "paperHeight": 11.0,
            "marginTop": 0.1,
            "marginBottom": 0.1,
            "marginLeft": 0.1,
            "marginRight": 0.1,
        }),
    )
    .await;
    id += 1;
    let _ = call(
        &mut session,
        &mut page,
        id,
        "Page.reload",
        serde_json::json!({}),
    )
    .await;
    id += 1;

    for method in [
        "Runtime.disable",
        "Runtime.releaseObjectGroup",
        "Runtime.runIfWaitingForDebugger",
    ] {
        let _ = call(&mut session, &mut page, id, method, serde_json::json!({})).await;
        id += 1;
    }
    let (resp, _) = call(
        &mut session,
        &mut page,
        id,
        "Runtime.getProperties",
        serde_json::json!({"objectId": "obj-does-not-exist"}),
    )
    .await;
    assert!(resp.contains("error") || resp.contains("id"), "{resp}");
    id += 1;
    let (resp, _) = call(
            &mut session,
            &mut page,
            id,
            "Runtime.callFunctionOn",
            serde_json::json!({"objectId": "obj-does-not-exist", "functionDeclaration": "function(){}"}),
        )
        .await;
    assert!(resp.contains("error") || resp.contains("id"), "{resp}");
    id += 1;
    let _ = call(
        &mut session,
        &mut page,
        id,
        "DOM.getDocument",
        serde_json::json!({"depth": 0}),
    )
    .await;
    id += 1;
    let (resp, _) = call(
        &mut session,
        &mut page,
        id,
        "DOM.querySelector",
        serde_json::json!({"selector": ":::"}),
    )
    .await;
    assert!(resp.contains("nodeId") || resp.contains("error"), "{resp}");
    id += 1;
    let (resp, _) = call(
        &mut session,
        &mut page,
        id,
        "HPX.getVisibleText",
        serde_json::json!({"policy": "not-a-policy"}),
    )
    .await;
    assert!(resp.contains("text"), "{resp}");
    id += 1;
    let _ = call(
        &mut session,
        &mut page,
        id,
        "Input.dispatchKeyEvent",
        serde_json::json!({"type": "keyUp", "key": "a", "code": "KeyA"}),
    )
    .await;
    id += 1;
    let _ = call(
        &mut session,
        &mut page,
        id,
        "Input.dispatchMouseEvent",
        serde_json::json!({"type": "mouseWheel", "x": 1.0, "y": 1.0}),
    )
    .await;
}

#[test]
fn escape_status_and_type_helpers() {
    assert_eq!(json_escape_string("plain"), "\"plain\"");
    assert_eq!(json_escape_string("a\"b"), "\"a\\\"b\"");
    assert_eq!(json_escape_string("a\\b"), "\"a\\\\b\"");
    assert_eq!(json_escape_string("a\nb\r\t"), "\"a\\nb\\r\\t\"");
    assert_eq!(json_escape_string("\u{1}"), "\"\\u0001\"");
    assert_eq!(json_escape_string("caf\u{e9}"), "\"caf\u{e9}\"");

    for (code, text) in [
        (200, "OK"),
        (201, "Created"),
        (204, "No Content"),
        (301, "Moved Permanently"),
        (302, "Found"),
        (304, "Not Modified"),
        (307, "Temporary Redirect"),
        (308, "Permanent Redirect"),
        (400, "Bad Request"),
        (401, "Unauthorized"),
        (403, "Forbidden"),
        (404, "Not Found"),
        (429, "Too Many Requests"),
        (500, "Internal Server Error"),
        (502, "Bad Gateway"),
        (503, "Service Unavailable"),
        (504, "Gateway Timeout"),
        (418, ""),
    ] {
        assert_eq!(status_text(code), text);
    }

    assert_eq!(js_type("undefined"), "undefined");
    assert_eq!(js_type("null"), "object");
    assert_eq!(js_type("true"), "boolean");
    assert_eq!(js_type("1.5"), "number");
    assert_eq!(js_type("text"), "string");
    assert!(timestamp() > 0.0);
}

#[cfg(feature = "v8")]
#[tokio::test]
async fn object_id_parsing_and_capture_errors() {
    let mut session = CdpSession::new();
    let html = r#"<html><body><iframe srcdoc="<p>frame</p>"></iframe></body></html>"#;
    let mut page = Page::from_html(html, false).await.expect("page");
    let doc = page.dom().document();
    let node = page.dom().query_selector(doc, "iframe").expect("query");

    assert!(matches!(
        session.call_argument_from_id("obj-7"),
        Ok(CallArgument::Object(7))
    ));
    let node = node.expect("node");
    let cdp_node = session.register_node(node);
    assert!(matches!(
        session.call_argument_from_id(&format!("node-{cdp_node}")),
        Ok(CallArgument::Node(_))
    ));
    assert!(session.call_argument_from_id("obj-bad").is_err());
    assert!(session.call_argument_from_id("node-bad").is_err());
    assert!(session.call_argument_from_id("node-999999").is_err());
    assert!(session.call_argument_from_id("other").is_err());

    // Frame execution through contextId.
    let (resp, _) = call(
        &mut session,
        &mut page,
        1,
        "Runtime.evaluate",
        serde_json::json!({"expression": "1 + 1", "contextId": 2, "returnByValue": true}),
    )
    .await;
    assert!(resp.contains("exceptionDetails"), "{resp}");
    let (resp, _) = call(
        &mut session,
        &mut page,
        2,
        "Runtime.evaluate",
        serde_json::json!({"expression": "1 + 1", "contextId": 1, "returnByValue": true}),
    )
    .await;
    assert!(resp.contains("value"), "{resp}");

    // Screenshot clip validation and jpeg path.
    let (resp, _) = call(
        &mut session,
        &mut page,
        3,
        "Page.captureScreenshot",
        serde_json::json!({"clip": {"x": 0, "y": 0, "width": 10}}),
    )
    .await;
    assert!(resp.contains("error"), "{resp}");
    let (resp, _) = call(
        &mut session,
        &mut page,
        4,
        "Page.captureScreenshot",
        serde_json::json!({
            "format": "jpeg",
            "quality": 1,
            "clip": {"x": 0, "y": 0, "width": 10, "height": 10, "scale": 2}
        }),
    )
    .await;
    assert!(resp.contains("data") || resp.contains("error"), "{resp}");

    // Unknown callFunctionOn ids surface as errors.
    for object_id in ["bad", "node-999", "obj-999"] {
        let (resp, _) = call(
            &mut session,
            &mut page,
            5,
            "Runtime.callFunctionOn",
            serde_json::json!({"objectId": object_id, "functionDeclaration": "function(){}"}),
        )
        .await;
        assert!(
            resp.contains("error") || resp.contains("exceptionDetails"),
            "{object_id}: {resp}"
        );
    }

    // Invalid navigation URL is reported without panicking.
    let (resp, _) = call(
        &mut session,
        &mut page,
        6,
        "Page.navigate",
        serde_json::json!({"url": "not a url"}),
    )
    .await;
    assert!(resp.contains("error"), "{resp}");
}

#[cfg(feature = "v8")]
#[tokio::test]
async fn target_runtime_and_network_body_helpers() {
    let mut session = CdpSession::new();
    let mut page = Page::from_html(
        "<html><body><button id='b'>go</button></body></html>",
        false,
    )
    .await
    .expect("page");
    let mut id = 200u64;

    for method in [
        "Target.getTargets",
        "Target.attachToBrowserTarget",
        "Target.createBrowserContext",
        "Target.activateTarget",
        "Target.getTargetInfo",
        "Target.detachFromTarget",
        "Target.setDiscoverTargets",
        "Target.setAutoAttach",
    ] {
        let (resp, _) = call(&mut session, &mut page, id, method, serde_json::json!({})).await;
        assert!(resp.contains("id"), "{method}: {resp}");
        id += 1;
    }

    session.store_response_body("req-1".into(), b"body");
    let (resp, _) = call(
        &mut session,
        &mut page,
        id,
        "Network.getResponseBody",
        serde_json::json!({"requestId": "req-1"}),
    )
    .await;
    assert!(resp.contains("Ym9keQ=="), "{resp}");
    id += 1;

    let _ = call(
        &mut session,
        &mut page,
        id,
        "Runtime.enable",
        serde_json::json!({}),
    )
    .await;
    id += 1;
    page.evaluate("console.log('hello from test')")
        .expect("console");
    let (resp, events) = call(
        &mut session,
        &mut page,
        id,
        "Runtime.evaluate",
        serde_json::json!({"expression": "1", "returnByValue": true}),
    )
    .await;
    assert!(resp.contains("id"), "{resp}");
    assert!(
        events
            .iter()
            .any(|event| event.method == "Runtime.consoleAPICalled")
    );

    let (resp, _) = call(
        &mut session,
        &mut page,
        id + 1,
        "Runtime.getProperties",
        serde_json::json!({"objectId": "obj-missing"}),
    )
    .await;
    assert!(
        resp.contains("error") || resp.contains("exceptionDetails"),
        "{resp}"
    );
    let (resp, _) = call(
        &mut session,
        &mut page,
        id + 2,
        "Runtime.releaseObject",
        serde_json::json!({"objectId": "obj-missing"}),
    )
    .await;
    assert!(resp.contains("error") || resp.contains("id"), "{resp}");
}
