//! Advanced WebSocket functionality with dual interaction patterns.
//!
//! This module provides a robust WebSocket client implementation with support for:
//!
//! - **Request-Response Pattern**: Send requests and await correlated responses with automatic
//!   timeout handling
//! - **Subscription Pattern**: Subscribe to topics and receive updates via broadcast channels
//! - **Auto-Reconnection**: Exponential backoff with jitter for reliable connections
//! - **Lock-Free Concurrency**: High-performance stores using `scc::HashMap`
//! - **Protocol Abstraction**: Exchange-agnostic via the [`ProtocolHandler`] trait
//!
//! # Architecture
//!
//! The WebSocket system uses a single-owner connection loop with a lightweight driver:
//!
//! ```text
//! ┌──────────────────┐    Commands     ┌────────────────────────┐
//! │ ConnectionHandle │───────────────▶ │ Connection Driver      │
//! │ (Clone)          │                 │ (reconnect/backoff)    │
//! └────────┬─────────┘                 └─────────┬──────────────┘
//!          │ Events                                   │
//!          ▼                                          ▼
//! ┌──────────────────┐                       ┌──────────────────┐
//! │ ConnectionStream │◀──────────────────────│ Connection Task  │
//! │ (Stream<Event>)  │                       │ (select! loop)   │
//! └──────────────────┘                       └───────┬──────────┘
//!                                                   ▼
//!                                    PendingRequestStore / SubscriptionStore
//! ```
//!
//! # Quick Start
//!
//! ## Request-Response Example
//!
//! ```rust,ignore
//! use hpx::transport::ws::{Connection, WsConfig};
//! use hpx::transport::ws::handlers::GenericJsonHandler;
//!
//! #[tokio::main]
//! async fn main() -> Result<(), Box<dyn std::error::Error>> {
//!     // Configure the WebSocket connection
//!     let config = WsConfig::new("wss://api.exchange.com/ws")
//!         .ping_interval(std::time::Duration::from_secs(30))
//!         .request_timeout(std::time::Duration::from_secs(10));
//!
//!     // Create a protocol handler
//!     let handler = GenericJsonHandler::new();
//!
//!     // Connect and split into handle + stream
//!     let connection = Connection::connect_stream(config, handler)?;
//!     let (handle, mut _stream) = connection.split();
//!
//!     // Send a request and await response
//!     let response: serde_json::Value = handle.request(&serde_json::json!({
//!         "method": "getOrderBook",
//!         "params": {"symbol": "BTCUSD"}
//!     })).await?;
//!
//!     println!("Response: {:?}", response);
//!     Ok(())
//! }
//! ```
//!
//! ## Subscription Example
//!
//! ```rust,ignore
//! use hpx::transport::ws::{Connection, WsConfig};
//! use hpx::transport::ws::handlers::GenericJsonHandler;
//!
//! #[tokio::main]
//! async fn main() -> Result<(), Box<dyn std::error::Error>> {
//!     let config = WsConfig::new("wss://api.exchange.com/ws");
//!     let handler = GenericJsonHandler::new();
//!     let connection = Connection::connect_stream(config, handler)?;
//!     let (handle, mut _stream) = connection.split();
//!
//!     // Subscribe to a topic
//!     let mut guard = handle.subscribe("orderbook.BTC").await?;
//!
//!     // Receive updates
//!     while let Some(msg) = guard.recv().await {
//!         println!("Update: {:?}", msg);
//!     }
//!
//!     Ok(())
//! }
//! ```
//!
//! # Creating a Custom Protocol Handler
//!
//! Implement [`ProtocolHandler`] for your exchange's specific protocol:
//!
//! ```rust
//! use hpx::transport::ws::{MessageKind, ProtocolHandler, RequestId, Topic, WsMessage};
//!
//! struct MyExchangeHandler;
//!
//! impl ProtocolHandler for MyExchangeHandler {
//!     fn classify_message(&self, message: &str) -> MessageKind {
//!         // Parse and classify the message
//!         if message.contains("\"type\":\"response\"") {
//!             MessageKind::Response
//!         } else if message.contains("\"type\":\"update\"") {
//!             MessageKind::Update
//!         } else {
//!             MessageKind::Unknown
//!         }
//!     }
//!
//!     fn extract_request_id(&self, message: &str) -> Option<RequestId> {
//!         // Extract ID from response
//!         None // Simplified
//!     }
//!
//!     fn extract_topic(&self, message: &str) -> Option<Topic> {
//!         // Extract topic from update
//!         None // Simplified
//!     }
//!
//!     fn build_subscribe(&self, topics: &[Topic], request_id: RequestId) -> WsMessage {
//!         WsMessage::text(format!(r#"{{"op":"subscribe","id":"{}"}}"#, request_id))
//!     }
//!
//!     fn build_unsubscribe(&self, topics: &[Topic], request_id: RequestId) -> WsMessage {
//!         WsMessage::text(format!(r#"{{"op":"unsubscribe","id":"{}"}}"#, request_id))
//!     }
//! }
//! ```
//!
//! # Configuration
//!
//! Use [`WsConfig`] to customize connection behavior:
//!
//! | Setting | Default | Description |
//! |---------|---------|-------------|
//! | `ping_interval` | 30s | Interval between heartbeat pings |
//! | `pong_timeout` | 10s | Max wait for pong response |
//! | `request_timeout` | 30s | Default request-response timeout |
//! | `reconnect_initial_delay` | 1s | Initial reconnection delay |
//! | `reconnect_max_delay` | 60s | Maximum reconnection delay |
//! | `max_pending_requests` | 1000 | Maximum concurrent pending requests |
//!
//! # Thread Safety
//!
//! All types in this module are designed for concurrent use:
//!
//! - [`ConnectionHandle`] is `Clone` and can be shared across tasks
//! - [`PendingRequestStore`] uses lock-free `scc::HashMap`
//! - [`SubscriptionStore`] uses lock-free `scc::HashMap`
//!
//! # Error Handling
//!
//! WebSocket operations return [`TransportResult<T>`](crate::transport::error::TransportResult).
//! Common error cases:
//!
//! - [`TransportError::RequestTimeout`](crate::transport::error::TransportError::RequestTimeout) - Request
//!   timed out
//! - [`TransportError::ConnectionClosed`](crate::transport::error::TransportError::ConnectionClosed) -
//!   Connection lost
//! - [`TransportError::CapacityExceeded`](crate::transport::error::TransportError::CapacityExceeded) - Too
//!   many pending requests
//!
//! # Module Structure
//!
//! - `config`: WebSocket connection configuration
//! - `types`: Core type definitions (RequestId, Topic, MessageKind)
//! - `protocol`: Protocol handler trait for exchange abstraction
//! - [`handlers`]: Ready-to-use protocol handler implementations
//! - `connection`: Single-task connection driver/task implementation
//! - `ws_client`: High-level client wrapper
//! - `pending`: Lock-free pending request management
//! - `subscription`: Lock-free subscription management

mod config;
/// Connection driver, handle, stream, and event types.
pub mod connection;
pub mod handlers;
mod keyed;
pub mod pending;
mod protocol;
mod subscription;
mod supervisor;
mod typed;
mod types;
mod ws_client;

// Re-export config types
pub use config::WsConfig;
pub use connection::{
    Connection, ConnectionEpoch, ConnectionHandle, ConnectionState, ConnectionStream, Event,
    IncomingMessage, SubscriptionGuard,
};
pub use keyed::KeyedConnectionManager;
// Re-export pending request store
pub use pending::PendingRequestStore;
// Re-export protocol types
pub use protocol::{FrameRoute, ProtocolHandler, WsMessage};
pub use subscription::SubscriptionStore;
pub use supervisor::KeyedWebSocketSupervisor;
pub use typed::{KeyedTypedWebSocketSupervisor, TypedSubscriptionGuard, TypedSubscriptionSpec};
// Re-export core types
pub use types::{MessageKind, RequestId, Topic};
pub use ws_client::WsClient;

/// A reusable WebSocket connection descriptor.
///
/// Mirrors alloy's `WsConnect`: the descriptor owns the URL/config and the
/// protocol handler, so a reconnect can rebuild the connection without the
/// caller re-assembling either.
#[derive(Debug)]
pub struct WsConnect<H> {
    config: WsConfig,
    handler: H,
}

impl<H> WsConnect<H> {
    /// Create a new descriptor.
    pub fn new(config: WsConfig, handler: H) -> Self {
        Self { config, handler }
    }

    /// The connection configuration.
    pub fn config(&self) -> &WsConfig {
        &self.config
    }

    /// The protocol handler.
    pub fn handler(&self) -> &H {
        &self.handler
    }
}

#[async_trait::async_trait]
impl<H> super::connect::TransportConnect for WsConnect<H>
where
    H: ProtocolHandler + Clone,
{
    type Transport = Connection;

    async fn connect(&self) -> crate::transport::error::TransportResult<Self::Transport> {
        Connection::connect_stream(self.config.clone(), self.handler.clone())
    }
}
