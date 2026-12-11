use std::fmt;

use crate::client::core::error::Parse;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) struct DecodedLength(u64);

impl From<Option<u64>> for DecodedLength {
    fn from(len: Option<u64>) -> Self {
        len.and_then(|len| {
            // If the length is u64::MAX, oh well, just reported chunked.
            Self::checked_new(len).ok()
        })
        .unwrap_or(Self::CHUNKED)
    }
}

const MAX_LEN: u64 = u64::MAX - 2;

impl DecodedLength {
    pub(crate) const CLOSE_DELIMITED: Self = Self(u64::MAX);
    pub(crate) const CHUNKED: Self = Self(u64::MAX - 1);
    pub(crate) const ZERO: Self = Self(0);

    #[cfg(test)]
    pub(crate) fn new(len: u64) -> Self {
        debug_assert!(len <= MAX_LEN);
        Self(len)
    }

    /// Takes the length as a content-length without other checks.
    ///
    /// Should only be called if previously confirmed this isn't
    /// CLOSE_DELIMITED or CHUNKED.
    #[inline]
    pub(crate) fn danger_len(self) -> u64 {
        debug_assert!(self.0 < Self::CHUNKED.0);
        self.0
    }

    /// Converts to an `Option<u64>` representing a Known or Unknown length.
    pub(crate) const fn into_opt(self) -> Option<u64> {
        match self {
            Self::CHUNKED | Self::CLOSE_DELIMITED => None,
            Self(known) => Some(known),
        }
    }

    /// Checks the `u64` is within the maximum allowed for content-length.
    pub(crate) fn checked_new(len: u64) -> Result<Self, Parse> {
        if len <= MAX_LEN {
            Ok(Self(len))
        } else {
            warn!("content-length bigger than maximum: {} > {}", len, MAX_LEN);
            Err(Parse::TooLarge)
        }
    }

    pub(crate) const fn sub_if(&mut self, amt: u64) {
        match *self {
            Self::CHUNKED | Self::CLOSE_DELIMITED => (),
            Self(ref mut known) => {
                *known -= amt;
            }
        }
    }

    /// Returns whether this represents an exact length.
    ///
    /// This includes 0, which of course is an exact known length.
    ///
    /// It would return false if "chunked" or otherwise size-unknown.
    pub(crate) const fn is_exact(&self) -> bool {
        self.0 <= MAX_LEN
    }
}

impl fmt::Debug for DecodedLength {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match *self {
            Self::CLOSE_DELIMITED => f.write_str("CLOSE_DELIMITED"),
            Self::CHUNKED => f.write_str("CHUNKED"),
            Self(n) => f.debug_tuple("DecodedLength").field(&n).finish(),
        }
    }
}

impl fmt::Display for DecodedLength {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match *self {
            Self::CLOSE_DELIMITED => f.write_str("close-delimited"),
            Self::CHUNKED => f.write_str("chunked encoding"),
            Self::ZERO => f.write_str("empty"),
            Self(n) => write!(f, "content-length ({n} bytes)"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sub_if_known() {
        let mut len = DecodedLength::new(30);
        len.sub_if(20);

        assert_eq!(len.0, 10);
    }

    #[test]
    fn sub_if_chunked() {
        let mut len = DecodedLength::CHUNKED;
        len.sub_if(20);

        assert_eq!(len, DecodedLength::CHUNKED);
    }

    #[test]
    fn checked_new_accepts_the_maximum_and_rejects_larger() {
        assert_eq!(
            DecodedLength::checked_new(MAX_LEN).unwrap().danger_len(),
            MAX_LEN
        );
        assert!(matches!(
            DecodedLength::checked_new(MAX_LEN + 1),
            Err(Parse::TooLarge)
        ));
    }

    #[test]
    fn from_option_maps_unknown_and_overflowing_lengths() {
        assert_eq!(DecodedLength::from(None), DecodedLength::CHUNKED);
        assert_eq!(DecodedLength::from(Some(u64::MAX)), DecodedLength::CHUNKED);
        assert_eq!(DecodedLength::from(Some(0)), DecodedLength::ZERO);
        assert_eq!(DecodedLength::from(Some(5)).danger_len(), 5);
    }

    #[test]
    fn accessors_and_display_cover_sentinels() {
        assert_eq!(DecodedLength::CHUNKED.into_opt(), None);
        assert_eq!(DecodedLength::CLOSE_DELIMITED.into_opt(), None);
        assert_eq!(DecodedLength::new(5).into_opt(), Some(5));
        assert!(DecodedLength::new(5).is_exact());
        assert!(!DecodedLength::CHUNKED.is_exact());

        assert_eq!(
            DecodedLength::new(5).to_string(),
            "content-length (5 bytes)"
        );
        assert_eq!(DecodedLength::ZERO.to_string(), "empty");
        assert_eq!(DecodedLength::CHUNKED.to_string(), "chunked encoding");
        assert_eq!(
            DecodedLength::CLOSE_DELIMITED.to_string(),
            "close-delimited"
        );
        assert_eq!(format!("{:?}", DecodedLength::CHUNKED), "CHUNKED");
    }
}
