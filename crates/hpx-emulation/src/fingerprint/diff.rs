//! Fingerprint diff utility.
//!
//! Compare two `BrowserFingerprint` instances and report differences.
//! Useful for understanding what changed between browser versions.

use super::{BrowserFingerprint, CipherSuite, Curve, SignatureAlgorithm};

/// Represents a single difference between two fingerprints.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FingerprintDiff {
    /// Browser name differs.
    NameChanged {
        /// Name of the old fingerprint.
        old: &'static str,
        /// Name of the new fingerprint.
        new: &'static str,
    },
    /// Browser version differs.
    VersionChanged {
        /// Version of the old fingerprint.
        old: &'static str,
        /// Version of the new fingerprint.
        new: &'static str,
    },
    /// TLS curves list differs.
    CurvesChanged {
        /// Curves of the old fingerprint.
        old: Vec<Curve>,
        /// Curves of the new fingerprint.
        new: Vec<Curve>,
    },
    /// TLS cipher suites differ.
    CipherSuitesChanged {
        /// Cipher suites of the old fingerprint.
        old: Vec<CipherSuite>,
        /// Cipher suites of the new fingerprint.
        new: Vec<CipherSuite>,
    },
    /// TLS signature algorithms differ.
    SignatureAlgorithmsChanged {
        /// Signature algorithms of the old fingerprint.
        old: Vec<SignatureAlgorithm>,
        /// Signature algorithms of the new fingerprint.
        new: Vec<SignatureAlgorithm>,
    },
    /// Extension permutation setting changed.
    PermuteExtensionsChanged {
        /// Permutation flag of the old fingerprint.
        old: bool,
        /// Permutation flag of the new fingerprint.
        new: bool,
    },
    /// ECH mode changed.
    EchModeChanged {
        /// ECH mode of the old fingerprint.
        old: super::EchMode,
        /// ECH mode of the new fingerprint.
        new: super::EchMode,
    },
    /// PSK setting changed.
    PreSharedKeyChanged {
        /// PSK flag of the old fingerprint.
        old: bool,
        /// PSK flag of the new fingerprint.
        new: bool,
    },
    /// ALPS new codepoint setting changed.
    AlpsNewCodepointChanged {
        /// ALPS codepoint flag of the old fingerprint.
        old: bool,
        /// ALPS codepoint flag of the new fingerprint.
        new: bool,
    },
    /// HTTP/2 initial window size changed.
    H2InitialWindowSizeChanged {
        /// Window size of the old fingerprint.
        old: u32,
        /// Window size of the new fingerprint.
        new: u32,
    },
    /// HTTP/2 max concurrent streams changed.
    H2MaxConcurrentStreamsChanged {
        /// Stream limit of the old fingerprint.
        old: Option<u32>,
        /// Stream limit of the new fingerprint.
        new: Option<u32>,
    },
    /// HTTP/2 enable_push changed.
    H2EnablePushChanged {
        /// Push flag of the old fingerprint.
        old: Option<bool>,
        /// Push flag of the new fingerprint.
        new: Option<bool>,
    },
    /// HTTP headers differ.
    HeadersChanged,
}

impl std::fmt::Display for FingerprintDiff {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NameChanged { old, new } => {
                write!(f, "Name: {old} -> {new}")
            }
            Self::VersionChanged { old, new } => {
                write!(f, "Version: {old} -> {new}")
            }
            Self::CurvesChanged { old, new } => {
                write!(
                    f,
                    "Curves: {} -> {}",
                    format_curves(old),
                    format_curves(new)
                )
            }
            Self::CipherSuitesChanged { old, new } => {
                write!(
                    f,
                    "Cipher suites: {} suites -> {} suites",
                    old.len(),
                    new.len()
                )
            }
            Self::SignatureAlgorithmsChanged { old, new } => {
                write!(f, "Signature algorithms: {} -> {}", old.len(), new.len())
            }
            Self::PermuteExtensionsChanged { old, new } => {
                write!(f, "Permute extensions: {old} -> {new}")
            }
            Self::EchModeChanged { old: _, new: _ } => {
                write!(f, "ECH mode changed")
            }
            Self::PreSharedKeyChanged { old, new } => {
                write!(f, "PSK: {old} -> {new}")
            }
            Self::AlpsNewCodepointChanged { old, new } => {
                write!(f, "ALPS new codepoint: {old} -> {new}")
            }
            Self::H2InitialWindowSizeChanged { old, new } => {
                write!(f, "H2 initial window size: {old} -> {new}")
            }
            Self::H2MaxConcurrentStreamsChanged { old, new } => {
                write!(f, "H2 max concurrent streams: {old:?} -> {new:?}")
            }
            Self::H2EnablePushChanged { old, new } => {
                write!(f, "H2 enable push: {old:?} -> {new:?}")
            }
            Self::HeadersChanged => {
                write!(f, "HTTP headers differ")
            }
        }
    }
}

fn format_curves(curves: &[Curve]) -> String {
    curves
        .iter()
        .map(|c| c.openssl_name())
        .collect::<Vec<_>>()
        .join(":")
}

/// Compares two `BrowserFingerprint` instances and returns a list of differences.
///
/// Returns an empty vector if the fingerprints are identical.
pub fn diff_fingerprints(
    old: &BrowserFingerprint,
    new: &BrowserFingerprint,
) -> Vec<FingerprintDiff> {
    let mut diffs = Vec::new();

    if old.name != new.name {
        diffs.push(FingerprintDiff::NameChanged {
            old: old.name,
            new: new.name,
        });
    }

    if old.version != new.version {
        diffs.push(FingerprintDiff::VersionChanged {
            old: old.version,
            new: new.version,
        });
    }

    // TLS diffs
    if old.tls.curves != new.tls.curves {
        diffs.push(FingerprintDiff::CurvesChanged {
            old: old.tls.curves.clone(),
            new: new.tls.curves.clone(),
        });
    }

    if old.tls.cipher_suites != new.tls.cipher_suites {
        diffs.push(FingerprintDiff::CipherSuitesChanged {
            old: old.tls.cipher_suites.clone(),
            new: new.tls.cipher_suites.clone(),
        });
    }

    if old.tls.signature_algorithms != new.tls.signature_algorithms {
        diffs.push(FingerprintDiff::SignatureAlgorithmsChanged {
            old: old.tls.signature_algorithms.clone(),
            new: new.tls.signature_algorithms.clone(),
        });
    }

    if old.tls.permute_extensions != new.tls.permute_extensions {
        diffs.push(FingerprintDiff::PermuteExtensionsChanged {
            old: old.tls.permute_extensions,
            new: new.tls.permute_extensions,
        });
    }

    if old.tls.ech_mode != new.tls.ech_mode {
        diffs.push(FingerprintDiff::EchModeChanged {
            old: old.tls.ech_mode,
            new: new.tls.ech_mode,
        });
    }

    if old.tls.pre_shared_key != new.tls.pre_shared_key {
        diffs.push(FingerprintDiff::PreSharedKeyChanged {
            old: old.tls.pre_shared_key,
            new: new.tls.pre_shared_key,
        });
    }

    if old.tls.alps_use_new_codepoint != new.tls.alps_use_new_codepoint {
        diffs.push(FingerprintDiff::AlpsNewCodepointChanged {
            old: old.tls.alps_use_new_codepoint,
            new: new.tls.alps_use_new_codepoint,
        });
    }

    // HTTP/2 diffs
    if old.http2.initial_window_size != new.http2.initial_window_size {
        diffs.push(FingerprintDiff::H2InitialWindowSizeChanged {
            old: old.http2.initial_window_size,
            new: new.http2.initial_window_size,
        });
    }

    if old.http2.max_concurrent_streams != new.http2.max_concurrent_streams {
        diffs.push(FingerprintDiff::H2MaxConcurrentStreamsChanged {
            old: old.http2.max_concurrent_streams,
            new: new.http2.max_concurrent_streams,
        });
    }

    if old.http2.enable_push != new.http2.enable_push {
        diffs.push(FingerprintDiff::H2EnablePushChanged {
            old: old.http2.enable_push,
            new: new.http2.enable_push,
        });
    }

    // Headers diff
    if old.headers != new.headers {
        diffs.push(FingerprintDiff::HeadersChanged);
    }

    diffs
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fingerprint::{EchMode, Http2Fingerprint, TlsFingerprint};

    fn make_test_fp(version: &'static str) -> BrowserFingerprint {
        BrowserFingerprint::new(
            "chrome",
            version,
            TlsFingerprint::default(),
            Http2Fingerprint::default(),
            vec![("user-agent", "test")],
        )
    }

    #[test]
    fn test_identical_fingerprints() {
        let a = make_test_fp("133");
        let b = make_test_fp("133");
        assert!(diff_fingerprints(&a, &b).is_empty());
    }

    #[test]
    fn test_version_diff() {
        let a = make_test_fp("133");
        let b = make_test_fp("134");
        let diffs = diff_fingerprints(&a, &b);
        assert_eq!(diffs.len(), 1);
        assert!(matches!(
            diffs[0],
            FingerprintDiff::VersionChanged {
                old: "133",
                new: "134"
            }
        ));
    }

    #[test]
    fn test_curves_diff() {
        let a = make_test_fp("133");
        let mut b = make_test_fp("134");
        b.tls.curves = vec![Curve::X25519MLKEM768, Curve::X25519];
        let diffs = diff_fingerprints(&a, &b);
        assert!(
            diffs
                .iter()
                .any(|d| matches!(d, FingerprintDiff::CurvesChanged { .. }))
        );
    }

    #[test]
    fn test_ech_diff() {
        let a = make_test_fp("133");
        let mut b = make_test_fp("133");
        b.tls.ech_mode = EchMode::Grease;
        let diffs = diff_fingerprints(&a, &b);
        assert!(
            diffs
                .iter()
                .any(|d| matches!(d, FingerprintDiff::EchModeChanged { .. }))
        );
    }

    #[test]
    fn test_fingerprint_diff_display_contains_values() {
        let diff = FingerprintDiff::NameChanged {
            old: "chrome",
            new: "firefox",
        };
        let s = diff.to_string();
        assert!(
            s.contains("chrome") && s.contains("firefox"),
            "expected both names in display, got: {s}"
        );
    }

    #[test]
    fn test_curves_diff_display_uses_openssl_names() {
        // Exercises both `Display for FingerprintDiff` and the private
        // `format_curves` helper (via the CurvesChanged arm).
        let diff = FingerprintDiff::CurvesChanged {
            old: vec![Curve::X25519, Curve::Secp256r1],
            new: vec![Curve::X25519MLKEM768],
        };
        let s = diff.to_string();
        assert!(s.contains("X25519"), "expected X25519 in display, got: {s}");
        assert!(s.contains("P-256"), "expected P-256 in display, got: {s}");
        assert!(
            s.contains("X25519MLKEM768"),
            "expected X25519MLKEM768 in display, got: {s}"
        );
    }

    #[test]
    fn diff_reports_every_changed_fingerprint_field() {
        let base = make_test_fp("133");

        let mut named = base.clone();
        named.name = "firefox";
        assert!(matches!(
            diff_fingerprints(&base, &named).as_slice(),
            [FingerprintDiff::NameChanged { .. }]
        ));

        let mut changed = base.clone();
        changed.tls.cipher_suites = vec![CipherSuite::Tls13Aes128GcmSha256];
        changed.tls.signature_algorithms = vec![SignatureAlgorithm::EcdsaSecp256r1Sha256];
        changed.tls.permute_extensions = true;
        changed.tls.pre_shared_key = true;
        changed.tls.alps_use_new_codepoint = true;
        changed.http2.initial_window_size = 1;
        changed.http2.max_concurrent_streams = Some(1);
        changed.http2.enable_push = Some(true);
        changed.headers = vec![("x-test", "1")];

        let diffs = diff_fingerprints(&base, &changed);
        assert!(
            diffs
                .iter()
                .any(|d| matches!(d, FingerprintDiff::CipherSuitesChanged { .. }))
        );
        assert!(
            diffs
                .iter()
                .any(|d| matches!(d, FingerprintDiff::SignatureAlgorithmsChanged { .. }))
        );
        assert!(
            diffs
                .iter()
                .any(|d| matches!(d, FingerprintDiff::PermuteExtensionsChanged { .. }))
        );
        assert!(
            diffs
                .iter()
                .any(|d| matches!(d, FingerprintDiff::PreSharedKeyChanged { .. }))
        );
        assert!(
            diffs
                .iter()
                .any(|d| matches!(d, FingerprintDiff::AlpsNewCodepointChanged { .. }))
        );
        assert!(
            diffs
                .iter()
                .any(|d| matches!(d, FingerprintDiff::H2InitialWindowSizeChanged { .. }))
        );
        assert!(
            diffs
                .iter()
                .any(|d| matches!(d, FingerprintDiff::H2MaxConcurrentStreamsChanged { .. }))
        );
        assert!(
            diffs
                .iter()
                .any(|d| matches!(d, FingerprintDiff::H2EnablePushChanged { .. }))
        );
        assert!(matches!(
            diffs.last(),
            Some(FingerprintDiff::HeadersChanged)
        ));

        // Every display arm must produce a non-empty line for reports.
        for diff in &diffs {
            assert!(!diff.to_string().is_empty());
        }
    }
}
