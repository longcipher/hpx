//! Authentication strategies for exchange APIs.
//!
//! This module provides various authentication methods commonly used by
//! cryptocurrency exchanges.

use std::time::{SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use hmac::{Hmac, Mac};
use http::header::HeaderMap;
use sha2::Sha256;
use url::{Url, form_urlencoded};

use crate::transport::error::{TransportError, TransportResult};

mod authentication;
mod signing_transport;

pub use signing_transport::*;
