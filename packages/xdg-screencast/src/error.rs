use ashpd::desktop::ResponseError;
use ashpd::PortalError;
use thiserror::Error;

/// Typed errors emitted by `xdg-screencast`.
#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum PortalScreencastError {
    /// The user denied or cancelled the XDG Desktop Portal screen cast prompt.
    #[error("Permission denied: {0}")]
    PermissionDenied(String),

    /// The XDG Desktop Portal or D-Bus session is unavailable or returned an error.
    #[error("Portal error: {0}")]
    PortalError(String),

    /// The portal session has been closed or revoked.
    #[error("Session closed: {0}")]
    #[allow(dead_code)]
    SessionClosed(String),
}

impl PortalScreencastError {
    /// Stable machine-readable error code prefix included in N-API error messages.
    pub fn code(&self) -> &'static str {
        match self {
            Self::PermissionDenied(_) => "PERMISSION_DENIED",
            Self::PortalError(_) => "PORTAL_ERROR",
            Self::SessionClosed(_) => "SESSION_CLOSED",
        }
    }

    /// Maps an `ashpd::Error` into a `PortalScreencastError`.
    pub fn from_ashpd(err: ashpd::Error) -> Self {
        match err {
            ashpd::Error::Response(ResponseError::Cancelled) => {
                Self::PermissionDenied("User cancelled the screen cast authorization dialog".into())
            }
            ashpd::Error::Response(ResponseError::Other) => {
                Self::PortalError("Portal request failed without a detailed reason".into())
            }
            ashpd::Error::Portal(PortalError::Cancelled(msg)) => {
                Self::PermissionDenied(if msg.is_empty() {
                    "Portal request cancelled".into()
                } else {
                    msg
                })
            }
            ashpd::Error::Portal(PortalError::NotAllowed(msg)) => {
                Self::PermissionDenied(if msg.is_empty() {
                    "Screen cast permission not allowed".into()
                } else {
                    msg
                })
            }
            ashpd::Error::PortalNotFound(iface) => {
                Self::PortalError(format!("Portal interface not found: {iface}"))
            }
            ashpd::Error::RequiresVersion(required, current) => Self::PortalError(format!(
                "ScreenCast portal version {required} required, found {current}"
            )),
            other => Self::PortalError(other.to_string()),
        }
    }
}

impl From<PortalScreencastError> for napi::Error {
    fn from(err: PortalScreencastError) -> Self {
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
                PortalScreencastError::PermissionDenied("cancelled".into()),
                "PERMISSION_DENIED",
            ),
            (
                PortalScreencastError::PortalError("no dbus".into()),
                "PORTAL_ERROR",
            ),
            (
                PortalScreencastError::SessionClosed("revoked".into()),
                "SESSION_CLOSED",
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

    #[test]
    fn maps_ashpd_errors_to_normalized_codes() {
        let cancelled =
            PortalScreencastError::from_ashpd(ashpd::Error::Response(ResponseError::Cancelled));
        assert!(matches!(cancelled, PortalScreencastError::PermissionDenied(_)));
        assert_eq!(cancelled.code(), "PERMISSION_DENIED");

        let not_allowed = PortalScreencastError::from_ashpd(ashpd::Error::Portal(
            PortalError::NotAllowed("denied".into()),
        ));
        assert!(matches!(
            not_allowed,
            PortalScreencastError::PermissionDenied(_)
        ));
        assert_eq!(not_allowed.code(), "PERMISSION_DENIED");

        let other =
            PortalScreencastError::from_ashpd(ashpd::Error::Response(ResponseError::Other));
        assert!(matches!(other, PortalScreencastError::PortalError(_)));
        assert_eq!(other.code(), "PORTAL_ERROR");
    }
}

