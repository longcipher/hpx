//! Generic SSE protocol handler implementation.
//!
//! [`GenericSseHandler`] classifies events based on simple heuristics:
//! - Events with non-empty data → [`SseMessageKind::Data`]
//! - Everything else (comments, empty data, etc.) → [`SseMessageKind::System`]

use crate::exchange::sse::{protocol::SseProtocolHandler, types::SseMessageKind};

/// A generic SSE handler that classifies events using simple heuristics.
///
/// Suitable for most SSE streams where no exchange-specific classification is
/// needed. Data events are forwarded, empty events are treated as system
/// heartbeats.
#[derive(Clone, Debug, Default)]
pub struct GenericSseHandler;

impl GenericSseHandler {
    /// Create a new generic SSE handler.
    #[must_use]
    pub fn new() -> Self {
        Self
    }
}

impl SseProtocolHandler for GenericSseHandler {
    fn classify_event(&self, event: &crate::sse::MessageEvent) -> SseMessageKind {
        // Data events (non-empty data payload)
        if !event.data.is_empty() {
            return SseMessageKind::Data;
        }

        // Heartbeat / system events (empty data)
        SseMessageKind::System
    }
}

#[cfg(test)]
#[expect(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::assert_is_empty,
    reason = "M-2 audited: test assertions may panic; `assert!(x.is_empty())` is idiomatic"
)]
mod tests {
    use std::{borrow::Cow, sync::Arc};

    use super::*;

    fn make_event(event: &'static str, data: &str, id: Option<&str>) -> crate::sse::MessageEvent {
        crate::sse::MessageEvent {
            event: Cow::Borrowed(event),
            data: data.to_string(),
            last_event_id: id.map(Arc::from),
        }
    }

    #[test]
    fn test_classify_data_event() {
        let handler = GenericSseHandler::new();
        let event = make_event("message", "{\"price\":42000}", Some("evt-1"));
        assert_eq!(handler.classify_event(&event), SseMessageKind::Data);
    }

    #[test]
    fn test_classify_system_event() {
        let handler = GenericSseHandler::new();
        let event = make_event("", "", None);
        assert_eq!(handler.classify_event(&event), SseMessageKind::System);
    }

    #[test]
    fn test_classify_named_event_no_data() {
        let handler = GenericSseHandler::new();
        // Named event type but no data → system
        let event = make_event("ping", "", None);
        assert_eq!(handler.classify_event(&event), SseMessageKind::System);
    }

    #[test]
    fn test_default_lifecycle_hooks() {
        let handler = GenericSseHandler::new();
        // These should not panic
        handler.on_connect();
        handler.on_disconnect();
    }

    #[test]
    fn test_default_should_retry() {
        let handler = GenericSseHandler::new();
        let err = crate::transport::error::TransportError::sse_stream_ended();
        assert!(handler.should_retry(&err));
    }
}
