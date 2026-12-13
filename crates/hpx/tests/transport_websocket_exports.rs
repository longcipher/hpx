//! Transport integration tests.
#![cfg(feature = "transport-ws")]
use hpx::transport::ws::{
    Connection, ConnectionEpoch, ConnectionHandle, ConnectionStream, Event,
    KeyedTypedWebSocketSupervisor, MessageKind, ProtocolHandler, RequestId, Topic,
    TypedSubscriptionGuard, TypedSubscriptionSpec, WsMessage,
};

#[derive(Clone)]
struct TestHandler;

impl ProtocolHandler for TestHandler {
    fn classify_message(&self, _message: &str) -> MessageKind {
        MessageKind::Unknown
    }

    fn extract_request_id(&self, _message: &str) -> Option<RequestId> {
        None
    }

    fn extract_topic(&self, _message: &str) -> Option<Topic> {
        None
    }

    fn build_subscribe(&self, _topics: &[Topic], _request_id: RequestId) -> WsMessage {
        WsMessage::text("{}")
    }

    fn build_unsubscribe(&self, _topics: &[Topic], _request_id: RequestId) -> WsMessage {
        WsMessage::text("{}")
    }
}

#[test]
fn websocket_exports_compile() {
    let _ = std::mem::size_of::<ConnectionEpoch>();
    let _ = std::mem::size_of::<ConnectionHandle>();
    let _ = std::mem::size_of::<ConnectionStream>();
    let _ = std::mem::size_of::<Event>();
    let _ = std::mem::size_of::<Connection>();
    let _ = std::mem::size_of::<TypedSubscriptionGuard<u8>>();
    let _ = std::mem::size_of::<TypedSubscriptionSpec<String, u8>>();
    let _ = std::mem::size_of::<KeyedTypedWebSocketSupervisor<String, TestHandler, String, u8>>();
}
