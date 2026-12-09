mod error;
mod portal;

use std::sync::Arc;

use napi_derive::napi;

use crate::portal::{parse_cursor_mode, start_portal_session, PortalSessionCore, PortalStreamMetadata};

#[napi(object)]
#[derive(Debug, Clone, Default)]
pub struct OpenSessionOptions {
    /// Optional portal restore token from a previous session.
    pub restore_token: Option<String>,
    /// Whether to allow selecting multiple monitors (defaults to true).
    pub multiple: Option<bool>,
    /// Cursor mode: 'embedded' (default), 'hidden', or 'metadata'.
    pub cursor_mode: Option<String>,
}

#[napi(object)]
#[derive(Debug, Clone)]
pub struct StreamMetadata {
    pub node_id: u32,
    pub x: Option<i32>,
    pub y: Option<i32>,
    pub width: Option<i32>,
    pub height: Option<i32>,
    pub source_type: String,
    pub id: Option<String>,
    pub pipewire_serial: Option<i64>,
}

impl From<&PortalStreamMetadata> for StreamMetadata {
    fn from(meta: &PortalStreamMetadata) -> Self {
        Self {
            node_id: meta.node_id,
            x: meta.x,
            y: meta.y,
            width: meta.width,
            height: meta.height,
            source_type: meta.source_type.clone(),
            id: meta.id.clone(),
            pipewire_serial: meta.pipewire_serial.and_then(|v| i64::try_from(v).ok()),
        }
    }
}

#[napi(object)]
#[derive(Debug, Clone)]
pub struct PortalSessionStatus {
    pub active: bool,
    pub portal_closed: bool,
    pub closed_reason: Option<String>,
    pub restore_token: Option<String>,
    pub fd: Option<i32>,
    pub streams: Vec<StreamMetadata>,
}

/// Active XDG Desktop Portal ScreenCast session handle.
#[napi]
pub struct PortalSession {
    inner: Arc<PortalSessionCore>,
}

#[napi]
impl PortalSession {
    /// PipeWire remote file descriptor returned by `OpenPipeWireRemote`, or `-1` once closed.
    #[napi(getter)]
    pub fn fd(&self) -> i32 {
        self.inner.fd()
    }

    /// Authorized PipeWire streams returned by the ScreenCast portal.
    #[napi(getter)]
    pub fn streams(&self) -> Vec<StreamMetadata> {
        self.inner.streams.iter().map(StreamMetadata::from).collect()
    }

    /// Restore token returned by the portal (`PersistMode::ExplicitlyRevoked`), if any.
    #[napi(getter)]
    pub fn restore_token(&self) -> Option<String> {
        self.inner.restore_token.clone()
    }

    /// Whether the portal session has been closed or revoked via D-Bus `Closed` or `close()`.
    #[napi(getter)]
    pub fn is_closed(&self) -> bool {
        self.inner.is_closed()
    }

    /// Recorded closure/revocation reason from the D-Bus `Closed` signal, if any.
    #[napi(getter)]
    pub fn closed_reason(&self) -> Option<String> {
        self.inner.closed_reason()
    }

    /// Returns a snapshot of the portal session status.
    #[napi]
    pub fn get_status(&self) -> PortalSessionStatus {
        let portal_closed = self.inner.is_closed();
        let raw_fd = self.inner.fd();
        PortalSessionStatus {
            active: !portal_closed,
            portal_closed,
            closed_reason: self.inner.closed_reason(),
            restore_token: self.inner.restore_token.clone(),
            fd: if !portal_closed && raw_fd >= 0 {
                Some(raw_fd)
            } else {
                None
            },
            streams: self.streams(),
        }
    }

    /// Closes the portal session on D-Bus, stops the `Closed` signal listener, and releases the PipeWire FD.
    #[napi]
    pub async fn close(&self) -> napi::Result<()> {
        self.inner.close().await.map_err(Into::into)
    }
}

/// Opens a Wayland ScreenCast session via `org.freedesktop.portal.ScreenCast` and returns
/// the PipeWire remote file descriptor, authorized stream metadata, and optional `restoreToken`.
#[napi]
pub async fn open_session(options: Option<OpenSessionOptions>) -> napi::Result<PortalSession> {
    let opts = options.unwrap_or_default();
    let multiple = opts.multiple.unwrap_or(true);
    let cursor_mode = parse_cursor_mode(opts.cursor_mode.as_deref())?;

    let core = start_portal_session(opts.restore_token.as_deref(), multiple, cursor_mode).await?;

    Ok(PortalSession {
        inner: Arc::new(core),
    })
}

