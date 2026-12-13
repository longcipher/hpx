use std::{
    pin::Pin,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    task::{Context, Poll},
    time::{Duration, Instant},
};

use crate::{
    Client,
    ws::{WebSocket, WebSocketRead, WebSocketRequestBuilder, WebSocketWrite, message::Message},
};
use async_trait::async_trait;
use bytes::Bytes;
use futures_util::{Stream, StreamExt};
use serde::{Serialize, de::DeserializeOwned};
use tokio::{
    sync::{broadcast, mpsc},
    time::{sleep, timeout},
};

use super::{
    config::WsConfig,
    pending::PendingRequestStore,
    protocol::{ProtocolHandler, WsMessage},
    subscription::SubscriptionStore,
    types::{MessageKind, RequestId, Topic},
};
use crate::{
    transport::error::{TransportError, TransportResult},
    transport::reconnect::BackoffConfig,
};

mod connection_epoch;
mod resolve_env_proxy_url_for;

pub use connection_epoch::*;
pub(crate) use resolve_env_proxy_url_for::*;

#[cfg(test)]
mod tests;
