//! Core type definitions for SSE event handling.

use std::fmt;

/// Classification of incoming SSE events (analogous to
/// [`websocket::MessageKind`](crate::transport::ws::MessageKind)).
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum SseMessageKind {
    /// A data event (has event type + data payload).
    Data,
    /// System/control event (heartbeat, ping comments).
    System,
    /// Retry directive from server.
    Retry,
    /// Unknown/unclassified event.
    Unknown,
}

impl SseMessageKind {
    /// Returns true if this is a data event.
    pub fn is_data(&self) -> bool {
        matches!(self, Self::Data)
    }

    /// Returns true if this is a system-level event.
    pub fn is_system(&self) -> bool {
        matches!(self, Self::System)
    }

    /// Returns true if this is a retry directive.
    pub fn is_retry(&self) -> bool {
        matches!(self, Self::Retry)
    }

    /// Returns true if this is an unknown/unclassified event.
    pub fn is_unknown(&self) -> bool {
        matches!(self, Self::Unknown)
    }
}

impl fmt::Display for SseMessageKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Data => write!(f, "Data"),
            Self::System => write!(f, "System"),
            Self::Retry => write!(f, "Retry"),
            Self::Unknown => write!(f, "Unknown"),
        }
    }
}

/// Wrapper around `MessageEvent` with classification metadata.
#[derive(Clone, Debug)]
pub struct SseEvent {
    /// The raw SSE message event from the hpx decoder.
    pub raw: crate::sse::MessageEvent,
    /// Classified message kind.
    pub kind: SseMessageKind,
}

impl SseEvent {
    /// Create a new SSE event with the given raw event and kind.
    pub fn new(raw: crate::sse::MessageEvent, kind: SseMessageKind) -> Self {
        Self { raw, kind }
    }

    /// Convenience accessor for the event's data field.
    pub fn data(&self) -> &str {
        &self.raw.data
    }

    /// Convenience accessor for the event type field.
    pub fn event_type(&self) -> &str {
        self.raw.event.as_ref()
    }

    /// Convenience accessor for the event ID field.
    pub fn id(&self) -> &str {
        self.raw.last_event_id.as_deref().map_or("", |s| s)
    }

    /// Convenience accessor for the retry duration.
    ///
    /// Retry directives are handled by the hpx EventSource layer;
    /// this method always returns `None`.
    pub fn retry(&self) -> Option<std::time::Duration> {
        None
    }
}

#[cfg(test)]
#[expect(
    clippy::assert_is_empty,
    reason = "M-2 audited: `assert!(x.is_empty())` is the idiomatic emptiness check"
)]
mod tests {
    use std::sync::Arc;

    use super::*;

    #[test]
    fn test_message_kind_is_data() {
        assert!(SseMessageKind::Data.is_data());
        assert!(!SseMessageKind::System.is_data());
        assert!(!SseMessageKind::Retry.is_data());
        assert!(!SseMessageKind::Unknown.is_data());
    }

    #[test]
    fn test_message_kind_is_system() {
        assert!(!SseMessageKind::Data.is_system());
        assert!(SseMessageKind::System.is_system());
        assert!(!SseMessageKind::Retry.is_system());
        assert!(!SseMessageKind::Unknown.is_system());
    }

    #[test]
    fn test_message_kind_is_retry() {
        assert!(!SseMessageKind::Data.is_retry());
        assert!(!SseMessageKind::System.is_retry());
        assert!(SseMessageKind::Retry.is_retry());
        assert!(!SseMessageKind::Unknown.is_retry());
    }

    #[test]
    fn test_message_kind_is_unknown() {
        assert!(!SseMessageKind::Data.is_unknown());
        assert!(!SseMessageKind::System.is_unknown());
        assert!(!SseMessageKind::Retry.is_unknown());
        assert!(SseMessageKind::Unknown.is_unknown());
    }

    #[test]
    fn test_message_kind_display() {
        assert_eq!(SseMessageKind::Data.to_string(), "Data");
        assert_eq!(SseMessageKind::System.to_string(), "System");
        assert_eq!(SseMessageKind::Retry.to_string(), "Retry");
        assert_eq!(SseMessageKind::Unknown.to_string(), "Unknown");
    }

    #[test]
    fn test_sse_event_accessors() {
        use std::borrow::Cow;

        let raw = crate::sse::MessageEvent {
            event: Cow::Borrowed("message"),
            data: "{\"price\": 42000}".to_string(),
            last_event_id: Some(Arc::from("evt-123")),
        };

        let event = SseEvent::new(raw, SseMessageKind::Data);

        assert_eq!(event.event_type(), "message");
        assert_eq!(event.data(), "{\"price\": 42000}");
        assert_eq!(event.id(), "evt-123");
        assert_eq!(event.retry(), None);
        assert!(event.kind.is_data());
    }

    #[test]
    fn test_sse_event_no_id() {
        use std::borrow::Cow;

        let raw = crate::sse::MessageEvent {
            event: Cow::Borrowed("update"),
            data: "hello".to_string(),
            last_event_id: None,
        };

        let event = SseEvent::new(raw, SseMessageKind::System);

        assert_eq!(event.event_type(), "update");
        assert_eq!(event.data(), "hello");
        assert!(event.id().is_empty());
        assert!(event.retry().is_none());
        assert!(event.kind.is_system());
    }
}
