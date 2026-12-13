//! Exchange client abstraction for REST APIs.
//!
//! This module provides a unified interface for interacting with
//! cryptocurrency exchange REST APIs.

use std::{
    future::Future,
    pin::Pin,
    sync::Arc,
    time::{Duration, Instant},
};

use crate::Client;
use async_trait::async_trait;
use bytes::Bytes;
use serde::{Serialize, de::DeserializeOwned};
use url::{Url, form_urlencoded};

use crate::{
    exchange::auth::{Authentication, SigningContext},
    transport::error::{TransportError, TransportResult},
    transport::rate_limit::{RateLimitClass, RateLimitManager},
    transport::typed::{RestLatency, TypedResponse},
};

mod emit_rest_latency;
mod exchange_client;
mod rest_config;

pub(crate) use emit_rest_latency::*;
pub use rest_config::*;

#[cfg(test)]
mod tests;
