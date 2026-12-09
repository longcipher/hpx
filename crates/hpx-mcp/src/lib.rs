//! Model Context Protocol server for `hpx-browser`.
//!
//! The server owns one [`Page`] on a current-thread runtime and exposes a
//! small, deterministic tool surface for agents: navigate, snapshot, click,
//! fill, evaluate, article extraction, screenshots and PDF.

// Unit tests are allowed to panic, unwrap, and print.
#![cfg_attr(
    test,
    allow(
        clippy::allow_attributes,
        clippy::assert_is_empty,
        clippy::expect_used,
        clippy::panic,
        clippy::unwrap_used,
        unfulfilled_lint_expectations,
    )
)]

use std::time::Duration;

use base64_simd::STANDARD as BASE64;
use hpx_browser::{
    article::ExtractOptions, page::Page, stealth::StealthProfile, visibility::VisibilityPolicy,
};
use serde::Serialize;
use serde_json::{Value, json};
use thiserror::Error;

/// Latest MCP protocol revision implemented by this server.
pub const LATEST_PROTOCOL_VERSION: &str = "2026-07-28";

/// Protocol revisions this server accepts on `initialize`.
///
/// The tool surface is transport-version independent, so older clients keep
/// working; an unknown revision is negotiated down to
/// [`LATEST_PROTOCOL_VERSION`].
pub const SUPPORTED_PROTOCOL_VERSIONS: &[&str] = &[
    "2024-11-05",
    "2025-03-26",
    "2025-06-18",
    "2025-11-25",
    "2026-07-28",
];

/// Server configuration.
#[derive(Debug, Clone)]
pub struct McpOptions {
    /// Enable stealth globals.
    pub stealth: bool,
    /// Stealth profile used when `stealth` is enabled.
    pub profile: Option<StealthProfile>,
    /// Allow loopback/private-network navigations.
    pub allow_private_network: bool,
    /// Per-tool navigation timeout.
    pub navigation_timeout: Duration,
}

impl Default for McpOptions {
    fn default() -> Self {
        Self {
            stealth: false,
            profile: None,
            allow_private_network: false,
            navigation_timeout: Duration::from_secs(30),
        }
    }
}

/// MCP protocol/server error.
#[derive(Debug, Error)]
pub enum McpError {
    /// The tool name is unknown.
    #[error("unknown tool: {0}")]
    UnknownTool(String),
    /// A required tool argument is missing or has the wrong type.
    #[error("invalid arguments for {tool}: {message}")]
    InvalidArguments {
        /// Tool name.
        tool: String,
        /// Human-readable detail.
        message: String,
    },
    /// A browser operation failed.
    #[error("browser error: {0}")]
    Browser(String),
}

/// One MCP tool definition.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolDefinition {
    /// Tool name.
    pub name: &'static str,
    /// Tool description.
    pub description: &'static str,
    /// JSON Schema for the input object.
    pub input_schema: Value,
}

/// The MCP server state.
#[derive(Debug)]
pub struct McpServer {
    page: Page,
    options: McpOptions,
}

impl McpServer {
    /// Create a server with a blank page.
    pub async fn new(options: McpOptions) -> Result<Self, McpError> {
        let options = McpOptions {
            navigation_timeout: if options.navigation_timeout.is_zero() {
                Duration::from_secs(30)
            } else {
                options.navigation_timeout
            },
            ..options
        };
        let mut page = Page::from_html("<html><body></body></html>", options.stealth)
            .await
            .map_err(|error| McpError::Browser(error.to_string()))?;
        if options.allow_private_network {
            page.set_allow_private_network(true);
        }
        if let Some(profile) = options.profile.clone() {
            page.set_profile(profile);
        }
        Ok(Self { page, options })
    }

    /// Handle one JSON-RPC message. Returns `None` for notifications.
    pub async fn handle(&mut self, message: &Value) -> Option<Value> {
        let id = match message.get("id").cloned() {
            Some(id) => id,
            None => return None,
        };
        let method = message.get("method").and_then(Value::as_str).unwrap_or("");
        let result = match method {
            "initialize" => {
                // Negotiate the protocol version: echo a version we
                // understand, otherwise advertise the latest one. The
                // server's tool surface is version-independent, so older
                // clients can keep using their revision.
                let requested = message
                    .get("params")
                    .and_then(|params| params.get("protocolVersion"))
                    .and_then(Value::as_str);
                let protocol_version = requested
                    .filter(|version| SUPPORTED_PROTOCOL_VERSIONS.contains(version))
                    .unwrap_or(LATEST_PROTOCOL_VERSION);
                Ok(json!({
                    "protocolVersion": protocol_version,
                    "capabilities": { "tools": {} },
                    "serverInfo": { "name": "hpx-mcp", "version": env!("CARGO_PKG_VERSION") }
                }))
            }
            "ping" => Ok(json!({})),
            "tools/list" => Ok(json!({ "tools": tool_definitions() })),
            "resources/list" => Ok(json!({ "resources": [] })),
            "prompts/list" => Ok(json!({ "prompts": [] })),
            "tools/call" => {
                self.call_tool(message.get("params").unwrap_or(&Value::Null))
                    .await
            }
            other => Err(json!({
                "code": -32601,
                "message": format!("method not found: {other}")
            })),
        };
        Some(match result {
            Ok(result) => json!({ "jsonrpc": "2.0", "id": id, "result": result }),
            Err(error) => json!({ "jsonrpc": "2.0", "id": id, "error": error }),
        })
    }

    async fn call_tool(&mut self, params: &Value) -> Result<Value, Value> {
        let name = params
            .get("name")
            .and_then(Value::as_str)
            .ok_or_else(|| json!({ "code": -32602, "message": "missing tool name" }))?;
        let arguments = params.get("arguments").cloned().unwrap_or(json!({}));
        match self.dispatch(name, &arguments).await {
            Ok(content) => Ok(json!({ "content": content, "isError": false })),
            Err(error) => Ok(json!({
                "content": [{ "type": "text", "text": error.to_string() }],
                "isError": true
            })),
        }
    }

    async fn dispatch(&mut self, name: &str, arguments: &Value) -> Result<Vec<Value>, McpError> {
        match name {
            "browser_navigate" => {
                let url = string_arg(name, arguments, "url")?;
                tokio::time::timeout(self.options.navigation_timeout, self.page.navigate(url))
                    .await
                    .map_err(|_| McpError::Browser(format!("navigation timed out: {url}")))?
                    .map_err(|error| McpError::Browser(error.to_string()))?;
                Ok(vec![text(
                    json!({
                        "url": self.page.url(),
                        "title": self.page.title(),
                        "status": self.page.status_code(),
                        "mimeType": self.page.mime_type(),
                    })
                    .to_string(),
                )])
            }
            "browser_snapshot" => {
                let markdown = self.page.to_markdown();
                Ok(vec![text(
                    json!({
                        "url": self.page.url(),
                        "title": self.page.title(),
                        "markdown": markdown,
                    })
                    .to_string(),
                )])
            }
            "browser_markdown" => Ok(vec![text(self.page.to_markdown())]),
            "browser_visible_text" => {
                let policy = arguments
                    .get("policy")
                    .and_then(Value::as_str)
                    .and_then(VisibilityPolicy::from_name)
                    .unwrap_or_default();
                Ok(vec![text(self.page.visible_text(policy))])
            }
            "browser_article" => {
                let options = ExtractOptions {
                    readability: true,
                    selector: arguments
                        .get("selector")
                        .and_then(Value::as_str)
                        .map(ToString::to_string),
                    markdown: true,
                    visibility: VisibilityPolicy::Moderate,
                };
                let article = self
                    .page
                    .extract_article(&options)
                    .map_err(|error| McpError::Browser(error.to_string()))?;
                let json = serde_json::to_string(&article)
                    .map_err(|error| McpError::Browser(error.to_string()))?;
                Ok(vec![text(json)])
            }
            "browser_evaluate" => {
                let expression = string_arg(name, arguments, "expression")?;
                let value = self
                    .page
                    .evaluate(expression)
                    .map_err(|error| McpError::Browser(error.to_string()))?;
                Ok(vec![text(value)])
            }
            "browser_click" => {
                let selector = string_arg(name, arguments, "selector")?;
                let selector = serde_json::to_string(selector).unwrap_or_else(|_| "\"\"".into());
                let result = self
                    .page
                    .evaluate(&format!(
                        "(() => {{ const el = document.querySelector({selector}); if (!el) return 'not-found'; el.click(); return 'clicked'; }})()"
                    ))
                    .map_err(|error| McpError::Browser(error.to_string()))?;
                if result == "not-found" {
                    return Err(McpError::Browser(format!(
                        "no element matched selector {selector}"
                    )));
                }
                Ok(vec![text(result)])
            }
            "browser_fill" => {
                let selector = string_arg(name, arguments, "selector")?;
                let value = string_arg(name, arguments, "value")?;
                let selector = serde_json::to_string(selector).unwrap_or_else(|_| "\"\"".into());
                let value = serde_json::to_string(value).unwrap_or_else(|_| "\"\"".into());
                let result = self
                    .page
                    .evaluate(&format!(
                        "(() => {{ const el = document.querySelector({selector}); if (!el) return 'not-found'; el.value = {value}; el.dispatchEvent(new Event('input', {{ bubbles: true }})); el.dispatchEvent(new Event('change', {{ bubbles: true }})); return 'filled'; }})()"
                    ))
                    .map_err(|error| McpError::Browser(error.to_string()))?;
                if result == "not-found" {
                    return Err(McpError::Browser(format!(
                        "no element matched selector {selector}"
                    )));
                }
                Ok(vec![text(result)])
            }
            "browser_screenshot" => {
                let png = self
                    .page
                    .capture_png(true, 1.0)
                    .map_err(|error| McpError::Browser(error.to_string()))?;
                Ok(vec![json!({
                    "type": "image",
                    "data": BASE64.encode_to_string(&png),
                    "mimeType": "image/png",
                })])
            }
            "browser_pdf" => {
                let pdf = self
                    .page
                    .print_to_pdf(true, 1.0)
                    .map_err(|error| McpError::Browser(error.to_string()))?;
                Ok(vec![json!({
                    "type": "text",
                    "text": BASE64.encode_to_string(&pdf),
                })])
            }
            other => Err(McpError::UnknownTool(other.to_string())),
        }
    }
}

fn text(value: String) -> Value {
    json!({ "type": "text", "text": value })
}

fn string_arg<'a>(tool: &str, arguments: &'a Value, name: &str) -> Result<&'a str, McpError> {
    arguments
        .get(name)
        .and_then(Value::as_str)
        .ok_or_else(|| McpError::InvalidArguments {
            tool: tool.to_string(),
            message: format!("missing string argument '{name}'"),
        })
}

/// Tool schemas advertised to MCP clients.
#[must_use]
pub fn tool_definitions() -> Vec<ToolDefinition> {
    vec![
        ToolDefinition {
            name: "browser_navigate",
            description: "Navigate to a URL and wait for the page to load.",
            input_schema: json!({
                "type": "object",
                "properties": { "url": { "type": "string" } },
                "required": ["url"]
            }),
        },
        ToolDefinition {
            name: "browser_snapshot",
            description: "Return the current URL, title and Markdown snapshot.",
            input_schema: json!({ "type": "object", "properties": {} }),
        },
        ToolDefinition {
            name: "browser_markdown",
            description: "Return the current page as Markdown.",
            input_schema: json!({ "type": "object", "properties": {} }),
        },
        ToolDefinition {
            name: "browser_visible_text",
            description: "Return visibility-filtered text (off/moderate/strict).",
            input_schema: json!({
                "type": "object",
                "properties": { "policy": { "type": "string", "enum": ["off", "moderate", "strict"] } }
            }),
        },
        ToolDefinition {
            name: "browser_article",
            description: "Extract the readable article (Readability).",
            input_schema: json!({
                "type": "object",
                "properties": { "selector": { "type": "string" } }
            }),
        },
        ToolDefinition {
            name: "browser_evaluate",
            description: "Evaluate a JavaScript expression in the page.",
            input_schema: json!({
                "type": "object",
                "properties": { "expression": { "type": "string" } },
                "required": ["expression"]
            }),
        },
        ToolDefinition {
            name: "browser_click",
            description: "Click the first element matching a CSS selector.",
            input_schema: json!({
                "type": "object",
                "properties": { "selector": { "type": "string" } },
                "required": ["selector"]
            }),
        },
        ToolDefinition {
            name: "browser_fill",
            description: "Fill an input and dispatch input/change events.",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "selector": { "type": "string" },
                    "value": { "type": "string" }
                },
                "required": ["selector", "value"]
            }),
        },
        ToolDefinition {
            name: "browser_screenshot",
            description: "Capture a full-page PNG.",
            input_schema: json!({ "type": "object", "properties": {} }),
        },
        ToolDefinition {
            name: "browser_pdf",
            description: "Render the page as a base64 PDF.",
            input_schema: json!({ "type": "object", "properties": {} }),
        },
    ]
}

/// Run the MCP server over stdio (newline-delimited JSON-RPC).
pub async fn run_stdio(options: McpOptions) -> Result<(), Box<dyn std::error::Error>> {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

    let mut server = McpServer::new(options).await?;
    let mut lines = BufReader::new(tokio::io::stdin()).lines();
    let mut stdout = tokio::io::stdout();
    while let Some(line) = lines.next_line().await? {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let message: Value = match serde_json::from_str(line) {
            Ok(message) => message,
            Err(error) => {
                let response = json!({
                    "jsonrpc": "2.0",
                    "id": null,
                    "error": { "code": -32700, "message": error.to_string() }
                });
                stdout.write_all(response.to_string().as_bytes()).await?;
                stdout.write_all(b"\n").await?;
                stdout.flush().await?;
                continue;
            }
        };
        if let Some(response) = server.handle(&message).await {
            stdout.write_all(response.to_string().as_bytes()).await?;
            stdout.write_all(b"\n").await?;
            stdout.flush().await?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn initialize_and_tools_list() {
        let mut server = McpServer::new(McpOptions::default()).await.unwrap();
        let response = server
            .handle(&json!({ "jsonrpc": "2.0", "id": 1, "method": "initialize" }))
            .await
            .unwrap();
        assert_eq!(response["result"]["serverInfo"]["name"], "hpx-mcp");

        let response = server
            .handle(&json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/list" }))
            .await
            .unwrap();
        let tools = response["result"]["tools"].as_array().unwrap();
        assert!(tools.iter().any(|tool| tool["name"] == "browser_navigate"));
    }

    #[tokio::test]
    async fn unknown_method_is_an_error() {
        let mut server = McpServer::new(McpOptions::default()).await.unwrap();
        let response = server
            .handle(&json!({ "jsonrpc": "2.0", "id": 1, "method": "nope" }))
            .await
            .unwrap();
        assert_eq!(response["error"]["code"], -32601);
    }

    #[tokio::test]
    async fn evaluate_tool_runs_js() {
        let mut server = McpServer::new(McpOptions::default()).await.unwrap();
        let response = server
            .handle(&json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "tools/call",
                "params": {
                    "name": "browser_evaluate",
                    "arguments": { "expression": "1 + 2" }
                }
            }))
            .await
            .unwrap();
        assert_eq!(response["result"]["content"][0]["text"], "3");
    }
}

#[tokio::test]
async fn protocol_negotiation_and_metadata_methods() {
    let mut server = McpServer::new(McpOptions::default()).await.unwrap();
    let response = server
        .handle(&json!({
            "jsonrpc": "2.0", "id": 1, "method": "initialize",
            "params": { "protocolVersion": "2025-03-26" }
        }))
        .await
        .unwrap();
    assert_eq!(response["result"]["protocolVersion"], "2025-03-26");

    let response = server
        .handle(&json!({
            "jsonrpc": "2.0", "id": 2, "method": "initialize",
            "params": { "protocolVersion": "unknown" }
        }))
        .await
        .unwrap();
    assert_eq!(
        response["result"]["protocolVersion"],
        LATEST_PROTOCOL_VERSION
    );

    for method in ["ping", "resources/list", "prompts/list"] {
        let response = server
            .handle(&json!({ "jsonrpc": "2.0", "id": 3, "method": method }))
            .await
            .unwrap();
        assert!(response.get("result").is_some(), "{method}: {response}");
    }

    assert!(
        server
            .handle(&json!({ "jsonrpc": "2.0", "method": "ping" }))
            .await
            .is_none()
    );
}

#[tokio::test]
async fn tool_call_error_paths() {
    let mut server = McpServer::new(McpOptions {
        navigation_timeout: Duration::ZERO,
        ..Default::default()
    })
    .await
    .unwrap();

    let missing_name = server
        .handle(&json!({
            "jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {}
        }))
        .await
        .unwrap();
    assert_eq!(missing_name["error"]["code"], -32602);

    for (name, arguments) in [
        ("browser_navigate", json!({})),
        ("browser_evaluate", json!({})),
        ("browser_click", json!({})),
        ("browser_fill", json!({"selector": "#x"})),
        ("nope", json!({})),
    ] {
        let response = server
            .handle(&json!({
                "jsonrpc": "2.0", "id": 2, "method": "tools/call",
                "params": { "name": name, "arguments": arguments }
            }))
            .await
            .unwrap();
        assert_eq!(response["result"]["isError"], true, "{name}: {response}");
    }

    let not_found = server
        .handle(&json!({
            "jsonrpc": "2.0", "id": 3, "method": "tools/call",
            "params": { "name": "browser_click", "arguments": { "selector": "#missing" } }
        }))
        .await
        .unwrap();
    assert_eq!(not_found["result"]["isError"], true);

    let fill_missing = server
            .handle(&json!({
                "jsonrpc": "2.0", "id": 4, "method": "tools/call",
                "params": { "name": "browser_fill", "arguments": { "selector": "#missing", "value": "v" } }
            }))
            .await
            .unwrap();
    assert_eq!(fill_missing["result"]["isError"], true);
}

#[tokio::test]
async fn content_tools_return_data() {
    let mut server = McpServer::new(McpOptions::default()).await.unwrap();
    server.page.reload_html(
        "<html><head><title>T</title></head><body><h1>Heading</h1><p>Text</p></body></html>",
        "https://example.com/",
    );
    for (id, name, arguments) in [
        (1, "browser_snapshot", json!({})),
        (2, "browser_markdown", json!({})),
        (3, "browser_visible_text", json!({"policy": "off"})),
        (4, "browser_article", json!({"selector": "body"})),
        (5, "browser_screenshot", json!({})),
        (6, "browser_pdf", json!({})),
    ] {
        let response = server
            .handle(&json!({
                "jsonrpc": "2.0", "id": id, "method": "tools/call",
                "params": { "name": name, "arguments": arguments }
            }))
            .await
            .unwrap();
        assert_eq!(response["result"]["isError"], false, "{name}: {response}");
        assert!(!response["result"]["content"].as_array().unwrap().is_empty());
    }
}

#[cfg(test)]
mod integration_tests {
    use axum::{Router, response::Html, routing::get};

    use super::*;

    async fn site() -> String {
        let app = Router::new().route(
            "/",
            get(|| async {
                Html(
                    "<html><body><button id='b' onclick='window.clicked=true'>go</button><input id='i'></body></html>",
                )
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        format!("http://{addr}/")
    }

    #[tokio::test]
    async fn navigate_click_and_fill_tools_work() {
        let url = site().await;
        let mut server = McpServer::new(McpOptions {
            allow_private_network: true,
            ..Default::default()
        })
        .await
        .unwrap();

        let response = server
            .handle(&json!({
                "jsonrpc": "2.0", "id": 1, "method": "tools/call",
                "params": { "name": "browser_navigate", "arguments": { "url": url } }
            }))
            .await
            .unwrap();
        assert_eq!(response["result"]["isError"], false, "{response}");

        server
            .handle(&json!({
                "jsonrpc": "2.0", "id": 2, "method": "tools/call",
                "params": { "name": "browser_click", "arguments": { "selector": "#b" } }
            }))
            .await
            .unwrap();
        let clicked = server
            .handle(&json!({
                "jsonrpc": "2.0", "id": 3, "method": "tools/call",
                "params": { "name": "browser_evaluate", "arguments": { "expression": "window.clicked === true" } }
            }))
            .await
            .unwrap();
        assert_eq!(clicked["result"]["content"][0]["text"], "true");

        server
            .handle(&json!({
                "jsonrpc": "2.0", "id": 4, "method": "tools/call",
                "params": { "name": "browser_fill", "arguments": { "selector": "#i", "value": "hello" } }
            }))
            .await
            .unwrap();
        let filled = server
            .handle(&json!({
                "jsonrpc": "2.0", "id": 5, "method": "tools/call",
                "params": { "name": "browser_evaluate", "arguments": { "expression": "document.getElementById('i').value" } }
            }))
            .await
            .unwrap();
        assert_eq!(filled["result"]["content"][0]["text"], "hello");
    }
}
