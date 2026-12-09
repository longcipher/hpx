//! This module contains the internal error type, which is used to represent errors, which have not yet affected the connection state

use std::{error::Error, fmt::Display};

use super::codes::Code;
use crate::{frame::FrameProtocolError, quic::ConnectionErrorIncoming};

/// This error type represents an internal error type, which is used
/// to represent errors, which have not yet affected the connection state
///
/// This error type is generated from the error types of h3s submodules or by the modules itself.
///
/// This error type is used in functions which handle a http3 connection state
#[derive(Debug, Clone, Hash)]
pub struct InternalConnectionError {
    /// The error code
    pub(crate) code: Code,
    /// The error message
    pub(crate) message: String,
}

impl InternalConnectionError {
    /// Create a new internal connection error
    pub const fn new(code: Code, message: String) -> Self {
        Self { code, message }
    }
    /// Creates a new internal connection error from a frame error
    pub fn got_frame_error(value: FrameProtocolError) -> Self {
        match value {
            FrameProtocolError::InvalidStreamId(id) => InternalConnectionError {
                code: Code::H3_ID_ERROR,
                message: format!("invalid stream id: {}", id),
            },
            FrameProtocolError::InvalidPushId(id) => InternalConnectionError {
                code: Code::H3_ID_ERROR,
                message: format!("invalid push id: {}", id),
            },
            FrameProtocolError::Settings(error) => InternalConnectionError {
                // TODO: Check spec which error code to return when a bad settings frame arrives on a stream which is not allowed to have settings
                //       At the moment, because the Frame is parsed before the stream type is checked, the H3_SETTINGS_ERROR is returned.
                //       Same for the InvalidStreamId and InvalidPushId
                    code: Code::H3_SETTINGS_ERROR,
                    message: error.to_string(),
            },
            //= https://www.rfc-editor.org/rfc/rfc9114#section-7.2.8
            //# These frame
            //# types MUST NOT be sent, and their receipt MUST be treated as a
            //# connection error of type H3_FRAME_UNEXPECTED.
            FrameProtocolError::ForbiddenFrame(number) => InternalConnectionError {
                    code: Code::H3_FRAME_UNEXPECTED,
                    message: format!("received a forbidden frame with number {}", number),
            },
            //= https://www.rfc-editor.org/rfc/rfc9114#section-7.1
            //# A frame payload that contains additional bytes
            //# after the identified fields or a frame payload that terminates before
            //# the end of the identified fields MUST be treated as a connection
            //# error of type H3_FRAME_ERROR.
            FrameProtocolError::InvalidFrameValue | FrameProtocolError::Malformed => InternalConnectionError {
                code: Code::H3_FRAME_ERROR,
                message: "frame payload that contains additional bytes after the identified fields or a frame payload that terminates before the end of the identified fields".to_string(),
            },
            }
    }
}

/// Error type which combines different internal errors
#[derive(Debug, Clone)]
pub enum ErrorOrigin {
    /// Internal Error
    Internal(InternalConnectionError),
    /// Quick layer error
    Quic(ConnectionErrorIncoming),
}

impl Display for ErrorOrigin {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ErrorOrigin::Internal(error) => write!(f, "Internal Error: {}", error.message),
            ErrorOrigin::Quic(error) => write!(f, "Quic Error: {:?}", error),
        }
    }
}

impl Error for ErrorOrigin {}

impl From<InternalConnectionError> for ErrorOrigin {
    fn from(error: InternalConnectionError) -> Self {
        ErrorOrigin::Internal(error)
    }
}

impl From<ConnectionErrorIncoming> for ErrorOrigin {
    fn from(error: ConnectionErrorIncoming) -> Self {
        ErrorOrigin::Quic(error)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        frame::FrameProtocolError,
        proto::{frame::SettingsError, push::PushId, stream::InvalidStreamId, varint::VarInt},
    };

    #[test]
    fn frame_errors_map_to_connection_codes() {
        let invalid_stream = InternalConnectionError::got_frame_error(
            FrameProtocolError::InvalidStreamId(InvalidStreamId(7)),
        );
        assert_eq!(invalid_stream.code, Code::H3_ID_ERROR);
        assert!(invalid_stream.message.contains('7'));

        let invalid_push =
            InternalConnectionError::got_frame_error(FrameProtocolError::InvalidPushId(
                PushId::try_from(VarInt::MAX.0 + 1).expect_err("invalid push id"),
            ));
        assert_eq!(invalid_push.code, Code::H3_ID_ERROR);
        assert!(
            invalid_push
                .message
                .contains(&format!("{:x}", VarInt::MAX.0 + 1))
        );

        let settings = InternalConnectionError::got_frame_error(FrameProtocolError::Settings(
            SettingsError::Malformed,
        ));
        assert_eq!(settings.code, Code::H3_SETTINGS_ERROR);
        assert_eq!(settings.message, "malformed settings frame");

        let forbidden =
            InternalConnectionError::got_frame_error(FrameProtocolError::ForbiddenFrame(0x5));
        assert_eq!(forbidden.code, Code::H3_FRAME_UNEXPECTED);
        assert!(forbidden.message.contains('5'));

        let invalid_frame =
            InternalConnectionError::got_frame_error(FrameProtocolError::InvalidFrameValue);
        assert_eq!(invalid_frame.code, Code::H3_FRAME_ERROR);
        let malformed = InternalConnectionError::got_frame_error(FrameProtocolError::Malformed);
        assert_eq!(malformed.code, Code::H3_FRAME_ERROR);
        assert_eq!(invalid_frame.message, malformed.message);
    }

    #[test]
    fn error_origin_displays_and_converts() {
        let internal = InternalConnectionError::new(Code::H3_INTERNAL_ERROR, "boom".to_string());
        let origin = ErrorOrigin::from(internal.clone());
        assert!(matches!(origin, ErrorOrigin::Internal(_)));
        assert_eq!(origin.to_string(), "Internal Error: boom");

        let quic = ErrorOrigin::from(ConnectionErrorIncoming::Timeout);
        assert!(matches!(quic, ErrorOrigin::Quic(_)));
        assert!(quic.to_string().starts_with("Quic Error: "));
    }
}
