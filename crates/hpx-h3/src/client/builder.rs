//! HTTP/3 client builder

use std::{
    marker::PhantomData,
    sync::{Arc, atomic::AtomicUsize},
};

use bytes::{Buf, Bytes};

use super::connection::{Connection, SendRequest};
use crate::{
    config::Config,
    connection::ConnectionInner,
    error::ConnectionError,
    quic::{self},
    shared_state::SharedState,
};

/// Start building a new HTTP/3 client
pub fn builder() -> Builder {
    Builder::new()
}

/// Create a new HTTP/3 client with default settings
pub async fn new<C, O>(
    conn: C,
) -> Result<(Connection<C, Bytes>, SendRequest<O, Bytes>), ConnectionError>
where
    C: quic::Connection<Bytes, OpenStreams = O>,
    O: quic::OpenStreams<Bytes>,
{
    //= https://www.rfc-editor.org/rfc/rfc9114#section-3.3
    //= type=implication
    //# Clients SHOULD NOT open more than one HTTP/3 connection to a given IP
    //# address and UDP port, where the IP address and port might be derived
    //# from a URI, a selected alternative service ([ALTSVC]), a configured
    //# proxy, or name resolution of any of these.
    Builder::new().build(conn).await
}

/// HTTP/3 client builder
///
/// Set the configuration for a new client.
///
/// # Examples
/// ```rust
/// # use hpx_h3::quic;
/// # async fn doc<C, O, B>(quic: C)
/// # where
/// #   C: quic::Connection<B, OpenStreams = O>,
/// #   O: quic::OpenStreams<B>,
/// #   B: bytes::Buf,
/// # {
/// let h3_conn = hpx_h3::client::builder()
///     .max_field_section_size(8192)
///     .build(quic)
///     .await
///     .expect("Failed to build connection");
/// # }
/// ```
pub struct Builder {
    config: Config,
}

impl Builder {
    pub(super) fn new() -> Self {
        Builder {
            config: Default::default(),
        }
    }

    // Not public API, just used in unit tests
    #[doc(hidden)]
    #[cfg(test)]
    pub fn send_settings(&mut self, value: bool) -> &mut Self {
        self.config.send_settings = value;
        self
    }

    /// Set the maximum header size this client is willing to accept
    ///
    /// See [header size constraints] section of the specification for details.
    ///
    /// [header size constraints]: https://www.rfc-editor.org/rfc/rfc9114.html#name-header-size-constraints
    pub const fn max_field_section_size(&mut self, value: u64) -> &mut Self {
        self.config.settings.max_field_section_size = value;
        self
    }

    /// Just like in HTTP/2, HTTP/3 also uses the concept of "grease"
    /// to prevent potential interoperability issues in the future.
    /// In HTTP/3, the concept of grease is used to ensure that the protocol can evolve
    /// and accommodate future changes without breaking existing implementations.
    pub const fn send_grease(&mut self, enabled: bool) -> &mut Self {
        self.config.send_grease = enabled;
        self
    }

    /// Indicates that the client supports HTTP/3 datagrams
    ///
    /// See: <https://www.rfc-editor.org/rfc/rfc9297#section-2.1.1>
    pub const fn enable_datagram(&mut self, enabled: bool) -> &mut Self {
        self.config.settings.enable_datagram = enabled;
        self
    }

    /// Enables the extended CONNECT protocol required for various HTTP/3 extensions.
    pub const fn enable_extended_connect(&mut self, value: bool) -> &mut Self {
        self.config.settings.enable_extended_connect = value;
        self
    }

    /// Sets the `QPACK_MAX_TABLE_CAPACITY` advertised by this endpoint.
    pub const fn qpack_max_table_capacity(&mut self, value: u64) -> &mut Self {
        // RFC 9204 caps the capacity at 2^30 - 1.
        self.config.settings.qpack_max_table_capacity = if value > 1_073_741_823 {
            1_073_741_823
        } else {
            value
        };
        self
    }

    /// Sets the `QPACK_MAX_BLOCKED_STREAMS` advertised by this endpoint.
    pub const fn qpack_blocked_streams(&mut self, value: u64) -> &mut Self {
        // RFC 9204 caps blocked streams at 2^16 - 1.
        self.config.settings.qpack_blocked_streams = if value > 65_535 { 65_535 } else { value };
        self
    }

    /// Set the wire order of SETTINGS identifiers.
    ///
    /// Identifiers not listed keep their default relative order after the
    /// explicitly ordered entries. Entries beyond the internal bound are
    /// ignored.
    pub fn settings_order(&mut self, order: &[crate::proto::frame::SettingId]) -> &mut Self {
        let take = order.len().min(crate::config::MAX_SETTINGS_ORDER);
        self.config.settings.order[..take].copy_from_slice(&order[..take]);
        self.config.settings.order_len = take;
        self
    }

    /// Append experimental `(identifier, value)` settings.
    ///
    /// Entries beyond the internal bound are ignored.
    pub fn experimental_settings(
        &mut self,
        settings: &[(crate::proto::frame::SettingId, u64)],
    ) -> &mut Self {
        let take = settings.len().min(crate::config::MAX_EXPERIMENTAL_SETTINGS);
        self.config.settings.extras[..take].copy_from_slice(&settings[..take]);
        self.config.settings.extras_len = take;
        self
    }

    /// Create a new HTTP/3 client from a `quic` connection
    pub async fn build<C, O, B>(
        &mut self,
        quic: C,
    ) -> Result<(Connection<C, B>, SendRequest<O, B>), ConnectionError>
    where
        C: quic::Connection<B, OpenStreams = O>,
        O: quic::OpenStreams<B>,
        B: Buf,
    {
        let open = quic.opener();
        let shared = SharedState::default();
        {
            let mut decoder = shared
                .qpack_decoder
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let _ = decoder.set_max_size(
                usize::try_from(self.config.settings.qpack_max_table_capacity)
                    .unwrap_or(usize::MAX),
            );
            let _ = decoder.set_max_blocked(
                usize::try_from(self.config.settings.qpack_blocked_streams).unwrap_or(usize::MAX),
            );
        }

        let conn_state = Arc::new(shared);

        let inner = ConnectionInner::new(quic, conn_state.clone(), self.config).await?;
        let send_request = SendRequest {
            open,
            conn_state,
            max_field_section_size: self.config.settings.max_field_section_size,
            sender_count: Arc::new(AtomicUsize::new(1)),
            send_grease_frame: self.config.send_grease,
            _buf: PhantomData,
        };

        Ok((
            Connection {
                inner,
                sent_closing: None,
                recv_closing: None,
            },
            send_request,
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::proto::frame::SettingId;

    #[test]
    fn builder_setters_apply_and_clamp() {
        let mut builder = Builder::new();
        builder
            .max_field_section_size(8192)
            .send_grease(false)
            .enable_datagram(true)
            .enable_extended_connect(true)
            .qpack_max_table_capacity(1 << 30)
            .qpack_blocked_streams(70_000)
            .settings_order(&[
                SettingId::MAX_HEADER_LIST_SIZE,
                SettingId::QPACK_MAX_BLOCKED_STREAMS,
            ])
            .experimental_settings(&[(SettingId::grease(), 7)]);
        assert_eq!(builder.config.settings.max_field_section_size, 8192);
        assert!(!builder.config.send_grease);
        assert!(builder.config.settings.enable_datagram);
        assert!(builder.config.settings.enable_extended_connect);
        assert_eq!(
            builder.config.settings.qpack_max_table_capacity,
            (1 << 30) - 1
        );
        assert_eq!(builder.config.settings.qpack_blocked_streams, 65_535);
        assert_eq!(builder.config.settings.order_len, 2);
        assert_eq!(
            builder.config.settings.order[0],
            SettingId::MAX_HEADER_LIST_SIZE
        );
        assert_eq!(builder.config.settings.extras_len, 1);

        // Values above the ordering capacity are ignored.
        let many = vec![SettingId::MAX_HEADER_LIST_SIZE; 32];
        builder.settings_order(&many);
        assert_eq!(
            builder.config.settings.order_len,
            crate::config::MAX_SETTINGS_ORDER
        );
    }
}
