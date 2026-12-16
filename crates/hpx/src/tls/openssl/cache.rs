//! OpenSSL adapter for the shared TLS session cache.
//!
//! The two-level LRU policy lives in [`crate::tls::session_cache`]; this module
//! only supplies the [`CachedSession`] implementation for OpenSSL's
//! [`SslSession`]. The connector imports the generic
//! `SessionCache`/`SessionKey` types directly from
//! [`crate::tls::session_cache`].

use openssl::ssl::{SslSession, SslVersion};

use crate::tls::session_cache::CachedSession;

impl CachedSession for SslSession {
    fn session_id(&self) -> &[u8] {
        self.id()
    }

    fn is_tls13(&self) -> bool {
        self.protocol_version() == SslVersion::TLS1_3
    }

    fn is_expired(&self, now: u64) -> bool {
        // `time()` is a C `long` here, so widen everything to add and compare
        // without overflow or sign conversions.
        i128::from(self.time()) + i128::from(self.timeout()) <= i128::from(now)
    }
}

#[cfg(test)]
mod tests {
    use std::{
        sync::{Arc, Mutex},
        time::Duration,
    };

    use openssl::ssl::{
        SslAcceptor, SslConnector, SslFiletype, SslMethod, SslSessionCacheMode, SslVerifyMode,
        SslVersion,
    };
    use tokio::{io::AsyncReadExt, net::TcpListener};

    use super::CachedSession;
    use crate::tls::session_cache::{SessionCache, SessionKey};

    const SERVER_CERT_PATH: &str =
        concat!(env!("CARGO_MANIFEST_DIR"), "/tests/support/mtls/server.crt");
    const SERVER_KEY_PATH: &str =
        concat!(env!("CARGO_MANIFEST_DIR"), "/tests/support/mtls/server.key");

    fn tls_acceptor(version: SslVersion) -> SslAcceptor {
        let mut acceptor = SslAcceptor::mozilla_intermediate_v5(SslMethod::tls()).unwrap();
        acceptor
            .set_certificate_chain_file(SERVER_CERT_PATH)
            .unwrap();
        acceptor
            .set_private_key_file(SERVER_KEY_PATH, SslFiletype::PEM)
            .unwrap();
        acceptor.set_min_proto_version(Some(version)).unwrap();
        acceptor.set_max_proto_version(Some(version)).unwrap();
        acceptor
            .set_session_id_context(b"session-cache-tests")
            .unwrap();
        acceptor.check_private_key().unwrap();
        acceptor.build()
    }

    async fn capture_session(version: SslVersion) -> openssl::ssl::SslSession {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let addr = listener.local_addr().unwrap();
        let acceptor = tls_acceptor(version);

        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let ssl = openssl::ssl::Ssl::new(acceptor.context()).unwrap();
            let stream = tokio_openssl::SslStream::new(ssl, stream).unwrap();
            let mut stream = stream;
            std::pin::Pin::new(&mut stream).accept().await.unwrap();
        });

        let sender = Arc::new(Mutex::new(None));
        let (tx, rx) = tokio::sync::oneshot::channel();
        sender.lock().unwrap().replace(tx);

        let mut connector = SslConnector::builder(SslMethod::tls()).unwrap();
        connector.set_verify(SslVerifyMode::NONE);
        connector.set_min_proto_version(Some(version)).unwrap();
        connector.set_max_proto_version(Some(version)).unwrap();
        connector
            .set_session_cache_mode(SslSessionCacheMode::CLIENT | SslSessionCacheMode::NO_INTERNAL);
        connector.set_new_session_callback({
            let sender = Arc::clone(&sender);
            move |_, session| {
                if let Some(tx) = sender.lock().unwrap().take() {
                    let _ = tx.send(session);
                }
            }
        });

        let config = connector.build().configure().unwrap();
        let ssl = config.into_ssl("localhost").unwrap();
        let stream = tokio::net::TcpStream::connect(addr).await.unwrap();
        let stream = tokio_openssl::SslStream::new(ssl, stream).unwrap();
        let mut stream = stream;
        std::pin::Pin::new(&mut stream).connect().await.unwrap();

        if version == SslVersion::TLS1_3 {
            let mut buf = [0_u8; 1];
            let _ = tokio::time::timeout(Duration::from_secs(1), stream.read(&mut buf)).await;
        }

        let session = tokio::time::timeout(Duration::from_secs(1), rx)
            .await
            .ok()
            .and_then(Result::ok)
            .or_else(|| stream.ssl().session().map(|session| session.to_owned()))
            .unwrap();

        server.await.unwrap();
        session
    }

    async fn capture_distinct_session(
        version: SslVersion,
        existing_id: &[u8],
    ) -> openssl::ssl::SslSession {
        for _ in 0..4 {
            let session = capture_session(version).await;
            if session.id() != existing_id {
                return session;
            }
        }

        panic!("failed to capture a distinct TLS session")
    }

    /// The `CachedSession` impl must classify real TLS 1.2/1.3 sessions.
    #[tokio::test]
    async fn cached_session_classifies_protocol_version() {
        let tls12 = capture_session(SslVersion::TLS1_2).await;
        assert!(!tls12.is_tls13());

        let tls13 = capture_session(SslVersion::TLS1_3).await;
        assert!(tls13.is_tls13());
    }

    #[tokio::test]
    async fn tls12_get_offers_the_newest_session() {
        let cache = SessionCache::<u64, openssl::ssl::SslSession>::with_capacity_and_shards(2, 4);
        let key = SessionKey(1_u64);
        let older = capture_session(SslVersion::TLS1_2).await;
        let newer = capture_distinct_session(SslVersion::TLS1_2, older.id()).await;

        cache.insert(key.clone(), older);
        cache.insert(key.clone(), newer.clone());

        // Twice: a TLS 1.2 session stays cached once offered.
        assert_eq!(cache.get(&key).unwrap().id(), newer.id());
        assert_eq!(cache.get(&key).unwrap().id(), newer.id());
    }

    #[tokio::test]
    async fn tls13_sessions_are_single_use() {
        let cache = SessionCache::<u64, openssl::ssl::SslSession>::with_capacity_and_shards(2, 4);
        let key = SessionKey(1_u64);
        let session = capture_session(SslVersion::TLS1_3).await;

        cache.insert(key.clone(), session.clone());

        let first = cache.get(&key).unwrap();
        assert_eq!(first.id(), session.id());
        // TLS 1.3 tickets are single-use: a second lookup must not find one.
        assert!(cache.get(&key).is_none());
    }
}
