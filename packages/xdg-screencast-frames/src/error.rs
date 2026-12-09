use thiserror::Error;

/// Typed errors emitted by `xdg-screencast-frames`.
#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum FrameCaptureError {
    /// The portal or PipeWire capture session has been closed or revoked.
    #[error("Session closed: {0}")]
    SessionClosed(String),

    /// One or more authorized monitor streams failed to deliver a valid active frame before timeout.
    #[error(
        "Stream timeout: expected {expected}, captured {captured}, missing nodeIds {missing_node_ids:?}: {reason}"
    )]
    StreamTimeout {
        expected: usize,
        captured: usize,
        missing_node_ids: Vec<u32>,
        reason: String,
    },

    /// A PipeWire stream, FD, or buffer mapping error occurred.
    #[error("Stream error: {0}")]
    StreamError(String),

    /// Frame validation or in-memory PNG encoding failed.
    #[error("Encoding error: {0}")]
    EncodingError(String),
}

impl FrameCaptureError {
    /// Stable machine-readable error code prefix included in N-API error messages.
    pub fn code(&self) -> &'static str {
        match self {
            Self::SessionClosed(_) => "SESSION_CLOSED",
            Self::StreamTimeout { .. } => "STREAM_TIMEOUT",
            Self::StreamError(_) => "STREAM_ERROR",
            Self::EncodingError(_) => "ENCODING_ERROR",
        }
    }
}

impl From<FrameCaptureError> for napi::Error {
    fn from(err: FrameCaptureError) -> Self {
        napi::Error::from_reason(format!("[{}] {}", err.code(), err))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn error_codes_and_messages() {
        let cases = vec![
            (
                FrameCaptureError::SessionClosed("revoked".into()),
                "SESSION_CLOSED",
            ),
            (
                FrameCaptureError::StreamTimeout {
                    expected: 2,
                    captured: 1,
                    missing_node_ids: vec![42],
                    reason: "stream paused".into(),
                },
                "STREAM_TIMEOUT",
            ),
            (
                FrameCaptureError::StreamError("negotiation failed".into()),
                "STREAM_ERROR",
            ),
            (
                FrameCaptureError::EncodingError("invalid stride".into()),
                "ENCODING_ERROR",
            ),
        ];

        for (err, expected_code) in cases {
            assert_eq!(err.code(), expected_code);
            let napi_err: napi::Error = err.clone().into();
            let prefix = format!("[{expected_code}]");
            assert!(
                napi_err.reason.starts_with(&prefix),
                "Expected '{}' to start with '{}'",
                napi_err.reason,
                prefix
            );
        }
    }
}

