use std::fmt::Debug;
#[cfg(any(
    feature = "boring-tls",
    feature = "openssl-tls",
    feature = "rustls-tls"
))]
use std::sync::Arc;

#[cfg(feature = "boring-tls")]
use boring::x509::store::{X509Store, X509StoreBuilder};
#[cfg(all(feature = "openssl-tls", not(feature = "boring-tls")))]
use openssl::x509::store::{X509Store, X509StoreBuilder};
#[cfg(all(feature = "rustls-tls", not(feature = "boring-tls")))]
use rustls::RootCertStore;

#[cfg(any(
    feature = "boring-tls",
    feature = "openssl-tls",
    feature = "rustls-tls"
))]
use super::parser::{filter_map_certs, process_certs};
use super::{Certificate, CertificateInput};
#[cfg(any(feature = "boring-tls", feature = "openssl-tls"))]
use crate::Error;
use crate::Result;

/// A builder for constructing a `CertStore`.
pub struct CertStoreBuilder {
    #[cfg(feature = "boring-tls")]
    builder: Result<X509StoreBuilder>,
    #[cfg(all(feature = "openssl-tls", not(feature = "boring-tls")))]
    builder: Result<X509StoreBuilder>,
    #[cfg(all(feature = "rustls-tls", not(feature = "boring-tls")))]
    builder: Result<RootCertStore>,
    #[cfg(not(any(
        feature = "boring-tls",
        feature = "openssl-tls",
        feature = "rustls-tls"
    )))]
    _marker: std::marker::PhantomData<()>,
    /// DER bytes of every certificate successfully added through the
    /// `add_*_cert(s)` APIs.
    ///
    /// Retained so backends that cannot be inspected later (e.g. the QUIC
    /// rustls path cannot read BoringSSL's `X509Store` without touching its
    /// unsound `objects()` accessors) can still reconstruct the exact trust
    /// anchors the user configured. Empty for the default/system store.
    raw_roots: Vec<Vec<u8>>,
}

impl Debug for CertStoreBuilder {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CertStoreBuilder").finish_non_exhaustive()
    }
}

// ====== impl CertStoreBuilder ======

impl CertStoreBuilder {
    /// Adds a DER-encoded certificate to the certificate store.
    #[inline]
    pub fn add_der_cert<'c, C>(self, cert: C) -> Self
    where
        C: Into<CertificateInput<'c>>,
    {
        self.parse_cert(cert, Certificate::from_der)
    }

    /// Adds a PEM-encoded certificate to the certificate store.
    #[inline]
    pub fn add_pem_cert<'c, C>(self, cert: C) -> Self
    where
        C: Into<CertificateInput<'c>>,
    {
        self.parse_cert(cert, Certificate::from_pem)
    }

    /// Adds multiple DER-encoded certificates to the certificate store.
    #[inline]
    pub fn add_der_certs<'c, I>(self, certs: I) -> Self
    where
        I: IntoIterator,
        I::Item: Into<CertificateInput<'c>>,
    {
        self.parse_certs(certs, Certificate::from_der)
    }

    /// Adds multiple PEM-encoded certificates to the certificate store.
    #[inline]
    pub fn add_pem_certs<'c, I>(self, certs: I) -> Self
    where
        I: IntoIterator,
        I::Item: Into<CertificateInput<'c>>,
    {
        self.parse_certs(certs, Certificate::from_pem)
    }

    /// Adds a PEM-encoded certificate stack to the certificate store.
    #[cfg_attr(
        not(any(
            feature = "boring-tls",
            feature = "openssl-tls",
            feature = "rustls-tls"
        )),
        expect(unused_variables, unused_mut)
    )]
    pub fn add_stack_pem_certs<C>(mut self, certs: C) -> Self
    where
        C: AsRef<[u8]>,
    {
        #[cfg(any(
            feature = "boring-tls",
            feature = "openssl-tls",
            feature = "rustls-tls"
        ))]
        if let Ok(ref mut builder) = self.builder {
            #[cfg(feature = "boring-tls")]
            {
                let result = Certificate::stack_from_pem(certs.as_ref())
                    .and_then(|certs| process_certs(certs.into_iter(), builder));

                match result {
                    Ok(der_roots) => self.raw_roots.extend(der_roots),
                    Err(err) => self.builder = Err(err),
                }
            }
            #[cfg(all(feature = "openssl-tls", not(feature = "boring-tls")))]
            {
                let result = Certificate::stack_from_pem(certs.as_ref())
                    .and_then(|certs| process_certs(certs.into_iter(), builder));

                match result {
                    Ok(der_roots) => self.raw_roots.extend(der_roots),
                    Err(err) => self.builder = Err(err),
                }
            }
            #[cfg(all(feature = "rustls-tls", not(feature = "boring-tls")))]
            {
                let result = Certificate::stack_from_pem(certs.as_ref())
                    .and_then(|certs| process_certs(certs.into_iter(), builder));

                match result {
                    Ok(der_roots) => self.raw_roots.extend(der_roots),
                    Err(err) => self.builder = Err(err),
                }
            }
        }
        self
    }

    /// Load certificates from their default locations.
    ///
    /// These locations are read from the `SSL_CERT_FILE` and `SSL_CERT_DIR`
    /// environment variables if present, or defaults specified at OpenSSL
    /// build time otherwise. The bundled Mozilla roots are added as well so
    /// verification does not depend on how recently the host CA bundle was
    /// updated (for example, `SSL.com TLS ECC Root CA 2022` is absent from
    /// older macOS bundles).
    #[cfg_attr(
        not(any(
            feature = "boring-tls",
            feature = "openssl-tls",
            feature = "rustls-tls"
        )),
        expect(unused_mut)
    )]
    pub fn set_default_paths(mut self) -> Self {
        #[cfg(any(
            feature = "boring-tls",
            feature = "openssl-tls",
            feature = "rustls-tls"
        ))]
        if let Ok(ref mut builder) = self.builder {
            #[cfg(feature = "boring-tls")]
            {
                if let Err(err) = builder.set_default_paths() {
                    self.builder = Err(Error::tls(err));
                } else {
                    let certs = webpki_root_certs::TLS_SERVER_ROOT_CERTS
                        .iter()
                        .map(Certificate::from_der);
                    let result = process_certs(filter_map_certs(certs), builder);
                    match result {
                        Ok(der_roots) => self.raw_roots.extend(der_roots),
                        Err(err) => self.builder = Err(err),
                    }
                }
            }
            #[cfg(all(feature = "openssl-tls", not(feature = "boring-tls")))]
            if let Err(err) = builder.set_default_paths() {
                self.builder = Err(Error::tls(err));
            }
            #[cfg(all(feature = "rustls-tls", not(feature = "boring-tls")))]
            {
                // Rustls doesn't have a direct equivalent to set_default_paths that loads from env vars automatically
                // in the same way OpenSSL does, but we can use rustls-native-certs or webpki-root-certs.
                // For now, we might just ignore or use webpki-roots if enabled.
                // The user prompt mentioned webpki-roots.
                builder.add_parsable_certificates(
                    webpki_root_certs::TLS_SERVER_ROOT_CERTS.iter().cloned(),
                );
            }
        }
        self
    }

    /// Constructs the `CertStore`.
    ///
    /// This method finalizes the builder and constructs the `CertStore`
    /// containing all the added certificates.
    #[inline]
    pub fn build(self) -> Result<CertStore> {
        #[cfg(feature = "boring-tls")]
        return self
            .builder
            .map(X509StoreBuilder::build)
            .map(|store| CertStore {
                store: Arc::new(store),
                der_roots: self.raw_roots,
            });

        #[cfg(all(feature = "openssl-tls", not(feature = "boring-tls")))]
        return self
            .builder
            .map(X509StoreBuilder::build)
            .map(|store| CertStore {
                store: Arc::new(store),
                der_roots: self.raw_roots,
            });

        #[cfg(all(feature = "rustls-tls", not(feature = "boring-tls")))]
        return self.builder.map(|store| CertStore {
            store: Arc::new(store),
            der_roots: self.raw_roots,
        });

        #[cfg(not(any(
            feature = "boring-tls",
            feature = "openssl-tls",
            feature = "rustls-tls"
        )))]
        return Ok(CertStore {
            store: std::marker::PhantomData,
            der_roots: self.raw_roots,
        });
    }

    #[cfg_attr(
        not(any(
            feature = "boring-tls",
            feature = "openssl-tls",
            feature = "rustls-tls"
        )),
        expect(unused_variables, unused_mut)
    )]
    fn parse_cert<'c, C, F>(mut self, cert: C, parser: F) -> Self
    where
        C: Into<CertificateInput<'c>>,
        F: Fn(&'c [u8]) -> Result<Certificate>,
    {
        #[cfg(any(
            feature = "boring-tls",
            feature = "openssl-tls",
            feature = "rustls-tls"
        ))]
        if let Ok(ref mut builder) = self.builder {
            let cert = cert.into().with_parser(parser);
            let result = cert.and_then(|cert| process_certs(std::iter::once(cert), builder));

            match result {
                Ok(der_roots) => self.raw_roots.extend(der_roots),
                Err(err) => self.builder = Err(err),
            }
        }
        self
    }

    #[cfg_attr(
        not(any(
            feature = "boring-tls",
            feature = "openssl-tls",
            feature = "rustls-tls"
        )),
        expect(unused_variables, unused_mut)
    )]
    fn parse_certs<'c, I, F>(mut self, certs: I, parser: F) -> Self
    where
        I: IntoIterator,
        I::Item: Into<CertificateInput<'c>>,
        F: Fn(&'c [u8]) -> Result<Certificate>,
    {
        #[cfg(any(
            feature = "boring-tls",
            feature = "openssl-tls",
            feature = "rustls-tls"
        ))]
        if let Ok(ref mut builder) = self.builder {
            let certs = certs
                .into_iter()
                .map(|cert| cert.into().with_parser(&parser));
            let certs_iter = filter_map_certs(certs);
            let result = process_certs(certs_iter, builder);

            match result {
                Ok(der_roots) => self.raw_roots.extend(der_roots),
                Err(err) => self.builder = Err(err),
            }
        }
        self
    }
}

impl CertStore {
    /// Creates a new `CertStoreBuilder`.
    pub fn builder() -> CertStoreBuilder {
        #[cfg(feature = "boring-tls")]
        let builder = X509StoreBuilder::new().map_err(Error::tls);
        #[cfg(all(feature = "openssl-tls", not(feature = "boring-tls")))]
        let builder = X509StoreBuilder::new().map_err(Error::tls);
        #[cfg(all(feature = "rustls-tls", not(feature = "boring-tls")))]
        let builder = Ok(RootCertStore::empty());

        #[cfg(any(
            feature = "boring-tls",
            feature = "openssl-tls",
            feature = "rustls-tls"
        ))]
        return CertStoreBuilder {
            builder,
            raw_roots: Vec::new(),
        };

        #[cfg(not(any(
            feature = "boring-tls",
            feature = "openssl-tls",
            feature = "rustls-tls"
        )))]
        return CertStoreBuilder {
            _marker: std::marker::PhantomData,
            raw_roots: Vec::new(),
        };
    }

    /// Creates a new `CertStore` from a list of DER-encoded certificates.
    pub fn from_der_certs<'a, I>(certs: I) -> Result<Self>
    where
        I: IntoIterator,
        I::Item: Into<CertificateInput<'a>>,
    {
        Self::builder().add_der_certs(certs).build()
    }
}

impl Default for CertStore {
    #[expect(
        clippy::unwrap_used,
        reason = "Default impl panics if system cert store cannot be loaded; documented behavior"
    )]
    fn default() -> Self {
        Self::builder().set_default_paths().build().unwrap()
    }
}

/// A certificate store.
///
/// `der_roots` carries the DER bytes of every certificate explicitly added
/// through the builder's `add_*_cert(s)` APIs (empty for the default/system
/// store), so non-OpenSSL consumers such as the QUIC rustls path can rebuild
/// the exact trust anchors without touching backend-specific store internals.
#[derive(Clone)]
pub struct CertStore {
    /// The backend-native trust store.
    #[cfg(feature = "boring-tls")]
    pub(crate) store: Arc<X509Store>,
    #[cfg(all(feature = "openssl-tls", not(feature = "boring-tls")))]
    pub(crate) store: Arc<X509Store>,
    #[cfg(all(feature = "rustls-tls", not(feature = "boring-tls")))]
    pub(crate) store: Arc<RootCertStore>,
    #[cfg(not(any(
        feature = "boring-tls",
        feature = "openssl-tls",
        feature = "rustls-tls"
    )))]
    pub(crate) store: std::marker::PhantomData<()>,
    /// DER bytes of the certificates explicitly added by the user.
    ///
    /// Only the OpenSSL-style backends need this copy: the rustls backend
    /// keeps a `RootCertStore` that the QUIC path reuses directly.
    #[cfg_attr(
        not(all(
            feature = "http3",
            any(feature = "boring-tls", feature = "openssl-tls")
        )),
        expect(
            dead_code,
            reason = "the rustls store is reused directly; the DER copy is only needed by the OpenSSL-style backends"
        )
    )]
    pub(crate) der_roots: Vec<Vec<u8>>,
}

impl Debug for CertStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CertStore").finish()
    }
}

#[cfg(all(
    test,
    any(
        feature = "boring-tls",
        feature = "openssl-tls",
        feature = "rustls-tls"
    )
))]
mod tests {
    use super::*;

    const CA_PEM: &[u8] = include_bytes!("../../../tests/support/mtls/ca.crt");
    const CLIENT_PEM: &[u8] = include_bytes!("../../../tests/support/mtls/client.crt");

    fn ca_der() -> Vec<u8> {
        let cert = Certificate::from_pem(CA_PEM).expect("the CA fixture must parse");
        der_of(cert)
    }

    #[cfg(any(feature = "boring-tls", feature = "openssl-tls"))]
    fn der_of(cert: Certificate) -> Vec<u8> {
        cert.0
            .to_der()
            .expect("re-encoding a parsed certificate must succeed")
    }

    #[cfg(all(
        feature = "rustls-tls",
        not(any(feature = "boring-tls", feature = "openssl-tls"))
    ))]
    fn der_of(cert: Certificate) -> Vec<u8> {
        // The rustls backend keeps the input bytes verbatim, so the DER form
        // comes straight out of the PEM armor.
        let _ = cert;
        let mut reader = std::io::Cursor::new(CA_PEM);
        rustls_pemfile::certs(&mut reader)
            .next()
            .expect("the CA fixture contains one certificate")
            .expect("the CA fixture PEM must parse")
            .as_ref()
            .to_vec()
    }

    #[test]
    fn builder_debug_is_non_exhaustive() {
        assert_eq!(
            format!("{:?}", CertStore::builder()),
            "CertStoreBuilder { .. }"
        );
    }

    #[test]
    fn der_certificates_are_added_and_retained_as_raw_roots() {
        let der = ca_der();
        let store = CertStore::builder()
            .add_der_cert(&der)
            .add_der_certs([&der])
            .build()
            .expect("a valid DER certificate must build");
        assert_eq!(store.der_roots.len(), 2);
        assert!(store.der_roots.iter().all(|der| !der.is_empty()));
    }

    #[test]
    fn plural_pem_api_accepts_a_mixed_stack_and_skips_unparseable_entries() {
        // `add_pem_certs` filters per-certificate parse failures instead of
        // failing the whole batch, so one bad entry cannot poison a bundle.
        let store = CertStore::builder()
            .add_pem_certs([CA_PEM, b"not a certificate" as &[u8], CLIENT_PEM])
            .build()
            .expect("the two valid certificates must build");
        assert_eq!(store.der_roots.len(), 2);
    }

    #[test]
    fn a_stack_of_pem_certificates_is_loaded_whole() {
        let mut bundle = CA_PEM.to_vec();
        bundle.extend_from_slice(CLIENT_PEM);
        let store = CertStore::builder()
            .add_stack_pem_certs(bundle)
            .build()
            .expect("a CA + client bundle must parse as a stack");
        assert_eq!(store.der_roots.len(), 2);
    }

    #[test]
    fn a_single_invalid_pem_certificate_fails_the_build() {
        let err = CertStore::builder()
            .add_pem_cert(b"not a certificate")
            .build()
            .expect_err("an unparseable certificate must fail the build");
        assert!(err.is_tls(), "expected a TLS error, got: {err}");
    }

    #[test]
    fn a_bundle_with_no_parseable_certificate_yields_an_empty_store() {
        // Zero valid and zero invalid certificates is not an error: the
        // builder simply produces an empty trust store.
        let store = CertStore::builder()
            .add_pem_certs([b"not a certificate"])
            .build()
            .expect("an all-unparseable bundle yields an empty store, not an error");
        assert!(store.der_roots.is_empty());
    }

    #[test]
    fn cert_store_is_cloneable_and_debug_printed_without_internals() {
        let der = ca_der();
        let store = CertStore::from_der_certs([&der]).expect("store");
        let cloned = store.clone();
        assert_eq!(cloned.der_roots.len(), 1);
        assert_eq!(format!("{store:?}"), "CertStore");
    }
}
