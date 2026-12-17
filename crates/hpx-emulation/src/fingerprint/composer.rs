//! Header composition with deduplication and priority.
//!
//! `HeaderComposer` builds HTTP header maps with proper deduplication:
//! custom headers take priority over fingerprint defaults.

use hpx::header::{HeaderMap, HeaderName, HeaderValue};

/// Composes HTTP headers with priority-based deduplication.
///
/// Custom headers (higher priority) override fingerprint headers (lower priority)
/// when they share the same header name. Header names are compared case-insensitively.
///
/// # Example
///
/// ```ignore
/// let composer = HeaderComposer::new()
///     .with_fingerprint_headers(fp_headers)
///     .with_custom_headers(vec![("user-agent", "custom-ua")]);
///
/// let headers = composer.compose();
/// // The custom user-agent overrides the fingerprint one.
/// ```
#[derive(Debug)]
pub struct HeaderComposer {
    fingerprint_headers: Vec<(String, String)>,
    custom_headers: Vec<(String, String)>,
}

impl HeaderComposer {
    /// Creates a new empty `HeaderComposer`.
    pub const fn new() -> Self {
        Self {
            fingerprint_headers: Vec::new(),
            custom_headers: Vec::new(),
        }
    }

    /// Adds fingerprint-derived headers (lower priority).
    pub fn with_fingerprint_headers<I, K, V>(mut self, headers: I) -> Self
    where
        I: IntoIterator<Item = (K, V)>,
        K: Into<String>,
        V: Into<String>,
    {
        self.fingerprint_headers = headers
            .into_iter()
            .map(|(k, v)| (k.into(), v.into()))
            .collect();
        self
    }

    /// Adds custom headers (higher priority, override fingerprint headers).
    pub fn with_custom_headers<I, K, V>(mut self, headers: I) -> Self
    where
        I: IntoIterator<Item = (K, V)>,
        K: Into<String>,
        V: Into<String>,
    {
        let new_headers: Vec<(String, String)> = headers
            .into_iter()
            .map(|(k, v)| (k.into(), v.into()))
            .collect();
        // Prepend new headers so they have higher priority
        self.custom_headers = new_headers.into_iter().chain(self.custom_headers).collect();
        self
    }

    /// Composes the final `HeaderMap` with deduplication.
    ///
    /// Returns an error if any header name or value is invalid.
    #[cfg_attr(feature = "hotpath", hotpath::measure)]
    pub fn compose(self) -> Result<HeaderMap, ComposeError> {
        let mut headers = HeaderMap::new();
        // Pre-size for every candidate header: without it the bucket array and
        // the entry vec grow by repeated reallocation across the inserts below.
        headers.reserve(self.custom_headers.len() + self.fingerprint_headers.len());

        // Custom headers first (higher priority). `HeaderName` normalizes and
        // compares case-insensitively, so the map itself is the dedup set:
        // this avoids a lowercase `String` and a hash-set entry per header.
        for (name, value) in self
            .custom_headers
            .iter()
            .chain(self.fingerprint_headers.iter())
        {
            if value.is_empty() {
                continue;
            }
            let header_name = name
                .parse::<HeaderName>()
                .map_err(|_| ComposeError::InvalidHeaderName(name.clone()))?;
            if headers.contains_key(&header_name) {
                continue;
            }
            let header_value = value
                .parse::<HeaderValue>()
                .map_err(|_| ComposeError::InvalidHeaderValue(value.clone()))?;
            headers.insert(header_name, header_value);
        }

        Ok(headers)
    }
}

impl Default for HeaderComposer {
    fn default() -> Self {
        Self::new()
    }
}

/// Error type for header composition.
#[derive(Debug, Clone)]
pub enum ComposeError {
    /// Invalid header name.
    InvalidHeaderName(String),
    /// Invalid header value.
    InvalidHeaderValue(String),
}

impl std::fmt::Display for ComposeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InvalidHeaderName(name) => write!(f, "Invalid header name: {name}"),
            Self::InvalidHeaderValue(value) => {
                write!(f, "Invalid header value: {value}")
            }
        }
    }
}

impl std::error::Error for ComposeError {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_custom_overrides_fingerprint() -> Result<(), Box<dyn std::error::Error>> {
        let composer = HeaderComposer::new()
            .with_fingerprint_headers(vec![
                ("user-agent", "fingerprint-ua"),
                ("accept", "text/html"),
            ])
            .with_custom_headers(vec![("user-agent", "custom-ua")]);

        let headers = composer.compose()?;
        assert_eq!(
            headers.get("user-agent").ok_or("user-agent missing")?,
            "custom-ua"
        );
        assert_eq!(headers.get("accept").ok_or("accept missing")?, "text/html");
        Ok(())
    }

    #[test]
    fn test_case_insensitive_dedup() -> Result<(), Box<dyn std::error::Error>> {
        let composer = HeaderComposer::new()
            .with_fingerprint_headers(vec![("User-Agent", "fp-ua")])
            .with_custom_headers(vec![("user-agent", "custom-ua")]);

        let headers = composer.compose()?;
        assert_eq!(
            headers.get("user-agent").ok_or("user-agent missing")?,
            "custom-ua"
        );
        Ok(())
    }

    #[test]
    fn test_empty_value_skipped() -> Result<(), Box<dyn std::error::Error>> {
        let composer = HeaderComposer::new()
            .with_fingerprint_headers(vec![("x-empty", ""), ("x-valid", "value")]);

        let headers = composer.compose()?;
        assert!(headers.get("x-empty").is_none());
        assert_eq!(headers.get("x-valid").ok_or("x-valid missing")?, "value");
        Ok(())
    }

    #[test]
    fn test_compose_error_display_messages() {
        assert_eq!(
            ComposeError::InvalidHeaderName("bad name".to_string()).to_string(),
            "Invalid header name: bad name"
        );
        assert_eq!(
            ComposeError::InvalidHeaderValue("bad value".to_string()).to_string(),
            "Invalid header value: bad value"
        );
    }

    #[test]
    fn test_duplicate_within_one_list_keeps_the_first_value()
    -> Result<(), Box<dyn std::error::Error>> {
        let composer = HeaderComposer::new()
            .with_custom_headers(vec![("accept", "first"), ("Accept", "second")]);
        let headers = composer.compose()?;
        assert_eq!(headers.get("accept").ok_or("accept missing")?, "first");
        Ok(())
    }

    #[test]
    fn test_default_composer_composes_no_headers() -> Result<(), Box<dyn std::error::Error>> {
        assert!(HeaderComposer::default().compose()?.is_empty());
        Ok(())
    }
}
