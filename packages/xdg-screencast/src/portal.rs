use std::os::fd::{AsRawFd, OwnedFd};
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::sync::{Arc, Mutex};

use ashpd::desktop::screencast::{
    CursorMode, Screencast, SelectSourcesOptions, SourceType,
};
use ashpd::desktop::{PersistMode, Session};
use futures_util::StreamExt;

use crate::error::PortalScreencastError;

/// Metadata for a single authorized PipeWire stream returned by the portal.
#[derive(Debug, Clone)]
pub struct PortalStreamMetadata {
    pub node_id: u32,
    pub x: Option<i32>,
    pub y: Option<i32>,
    pub width: Option<i32>,
    pub height: Option<i32>,
    pub source_type: String,
    pub id: Option<String>,
    pub pipewire_serial: Option<u64>,
}

/// Parses an optional cursor mode string, defaulting to embedded cursor mode.
pub fn parse_cursor_mode(mode: Option<&str>) -> Result<CursorMode, PortalScreencastError> {
    match mode {
        None | Some("") | Some("embedded") => Ok(CursorMode::EMBEDDED),
        Some("hidden") => Ok(CursorMode::HIDDEN),
        Some("metadata") => Ok(CursorMode::METADATA),
        Some(other) => Err(PortalScreencastError::PortalError(format!(
            "Invalid cursorMode '{other}': expected 'embedded', 'hidden', or 'metadata'"
        ))),
    }
}

fn format_source_type(source_type: Option<SourceType>) -> String {
    match source_type {
        Some(st) if st.contains(SourceType::MONITOR) => "monitor".to_string(),
        Some(st) if st.contains(SourceType::WINDOW) => "window".to_string(),
        Some(st) if st.contains(SourceType::VIRTUAL) => "virtual".to_string(),
        _ => "unknown".to_string(),
    }
}

/// Active XDG Desktop Portal ScreenCast session with live D-Bus `Closed` monitoring.
pub struct PortalSessionCore {
    session: Arc<Session<Screencast>>,
    pw_fd: Mutex<Option<OwnedFd>>,
    fd_raw: AtomicI32,
    pub streams: Vec<PortalStreamMetadata>,
    pub restore_token: Option<String>,
    closed: Arc<AtomicBool>,
    dbus_closed: AtomicBool,
    closed_reason: Arc<Mutex<Option<String>>>,
    closed_task: Mutex<Option<tokio::task::JoinHandle<()>>>,
    tokio_handle: Option<tokio::runtime::Handle>,
}

impl PortalSessionCore {
    /// Returns the raw PipeWire remote file descriptor, or `-1` once closed.
    pub fn fd(&self) -> i32 {
        if self.is_closed() {
            return -1;
        }
        self.fd_raw.load(Ordering::SeqCst)
    }

    /// Returns whether the portal session has been closed or revoked.
    pub fn is_closed(&self) -> bool {
        self.closed.load(Ordering::SeqCst)
    }

    /// Returns the recorded closure/revocation reason, if any.
    pub fn closed_reason(&self) -> Option<String> {
        self.closed_reason
            .lock()
            .ok()
            .and_then(|guard| guard.clone())
    }

    /// Explicitly closes the XDG Desktop Portal session, releases the PipeWire FD,
    /// and cancels the D-Bus signal listener. Idempotent.
    pub async fn close(&self) -> Result<(), PortalScreencastError> {
        let was_closed = self.closed.swap(true, Ordering::SeqCst);
        self.fd_raw.store(-1, Ordering::SeqCst);

        if let Ok(mut fd_guard) = self.pw_fd.lock() {
            fd_guard.take();
        }
        if let Ok(mut task_guard) = self.closed_task.lock() {
            if let Some(handle) = task_guard.take() {
                handle.abort();
            }
        }

        if !self.dbus_closed.swap(true, Ordering::SeqCst) && !was_closed {
            self.session
                .close()
                .await
                .map_err(PortalScreencastError::from_ashpd)?;
        }

        Ok(())
    }
}

impl Drop for PortalSessionCore {
    fn drop(&mut self) {
        let was_closed = self.closed.swap(true, Ordering::SeqCst);
        self.fd_raw.store(-1, Ordering::SeqCst);
        if let Ok(mut fd_guard) = self.pw_fd.lock() {
            fd_guard.take();
        }
        if let Ok(mut task_guard) = self.closed_task.lock() {
            if let Some(handle) = task_guard.take() {
                handle.abort();
            }
        }
        if !self.dbus_closed.swap(true, Ordering::SeqCst) && !was_closed {
            if let Some(ref handle) = self.tokio_handle {
                let session = Arc::clone(&self.session);
                handle.spawn(async move {
                    let _ = session.close().await;
                });
            }
        }
    }
}

/// Opens a ScreenCast portal session, authorizes monitor sources, and obtains the PipeWire remote FD.
pub async fn start_portal_session(
    restore_token: Option<&str>,
    multiple: bool,
    cursor_mode: CursorMode,
) -> Result<PortalSessionCore, PortalScreencastError> {
    let proxy = Screencast::new()
        .await
        .map_err(PortalScreencastError::from_ashpd)?;

    let session = Arc::new(
        proxy
            .create_session(Default::default())
            .await
            .map_err(PortalScreencastError::from_ashpd)?,
    );

    let closed = Arc::new(AtomicBool::new(false));
    let closed_reason = Arc::new(Mutex::new(None));

    let (sub_tx, sub_rx) = tokio::sync::oneshot::channel::<Result<(), PortalScreencastError>>();
    let session_for_task = Arc::clone(&session);
    let closed_flag = Arc::clone(&closed);
    let reason_ref = Arc::clone(&closed_reason);
    let closed_task = tokio::spawn(async move {
        let mut closed_signal = match session_for_task.receive_closed().await {
            Ok(sig) => {
                let _ = sub_tx.send(Ok(()));
                sig
            }
            Err(err) => {
                let _ = sub_tx.send(Err(PortalScreencastError::from_ashpd(err)));
                return;
            }
        };

        if let Some(details) = closed_signal.next().await {
            let reason = if details.is_empty() {
                "Portal session closed or revoked by user/compositor".to_string()
            } else {
                format!("Portal session closed ({details:?})")
            };
            if let Ok(mut guard) = reason_ref.lock() {
                *guard = Some(reason);
            }
            closed_flag.store(true, Ordering::SeqCst);
        } else {
            if let Ok(mut guard) = reason_ref.lock() {
                if guard.is_none() {
                    *guard = Some("Portal D-Bus session closed".to_string());
                }
            }
            closed_flag.store(true, Ordering::SeqCst);
        }
    });

    match sub_rx.await {
        Ok(Ok(())) => {}
        Ok(Err(err)) => {
            closed_task.abort();
            let _ = session.close().await;
            return Err(err);
        }
        Err(_) => {
            closed_task.abort();
            let _ = session.close().await;
            return Err(PortalScreencastError::PortalError(
                "Portal Closed signal listener exited unexpectedly".into(),
            ));
        }
    }

    let mut select_opts = SelectSourcesOptions::default()
        .set_sources(SourceType::MONITOR)
        .set_multiple(multiple)
        .set_cursor_mode(cursor_mode)
        .set_persist_mode(PersistMode::ExplicitlyRevoked);

    if let Some(token) = restore_token.filter(|t| !t.is_empty()) {
        select_opts = select_opts.set_restore_token(token);
    }

    if let Err(err) = proxy
        .select_sources(session.as_ref(), select_opts)
        .await
        .and_then(|req| req.response())
    {
        closed_task.abort();
        let _ = session.close().await;
        return Err(PortalScreencastError::from_ashpd(err));
    }

    let start_response = match proxy.start(session.as_ref(), None, Default::default()).await {
        Ok(req) => match req.response() {
            Ok(resp) => resp,
            Err(err) => {
                closed_task.abort();
                let _ = session.close().await;
                return Err(PortalScreencastError::from_ashpd(err));
            }
        },
        Err(err) => {
            closed_task.abort();
            let _ = session.close().await;
            return Err(PortalScreencastError::from_ashpd(err));
        }
    };

    let streams: Vec<PortalStreamMetadata> = start_response
        .streams()
        .iter()
        .map(|s| PortalStreamMetadata {
            node_id: s.pipe_wire_node_id(),
            x: s.position().map(|(x, _)| x),
            y: s.position().map(|(_, y)| y),
            width: s.size().map(|(w, _)| w),
            height: s.size().map(|(_, h)| h),
            source_type: format_source_type(s.source_type()),
            id: s.id().map(ToOwned::to_owned),
            pipewire_serial: s.pipewire_serial(),
        })
        .collect();

    if streams.is_empty() {
        closed_task.abort();
        let _ = session.close().await;
        return Err(PortalScreencastError::PermissionDenied(
            "No monitor streams were granted by the ScreenCast portal".into(),
        ));
    }

    let new_restore_token = start_response.restore_token().map(ToOwned::to_owned);

    let pw_fd = match proxy
        .open_pipe_wire_remote(session.as_ref(), Default::default())
        .await
    {
        Ok(fd) => fd,
        Err(err) => {
            closed_task.abort();
            let _ = session.close().await;
            return Err(PortalScreencastError::from_ashpd(err));
        }
    };

    if closed.load(Ordering::SeqCst) {
        closed_task.abort();
        drop(pw_fd);
        let reason = closed_reason
            .lock()
            .ok()
            .and_then(|guard| guard.clone())
            .unwrap_or_else(|| "Portal session closed during initialization".into());
        return Err(PortalScreencastError::SessionClosed(reason));
    }

    let fd_raw = pw_fd.as_raw_fd();

    Ok(PortalSessionCore {
        session,
        pw_fd: Mutex::new(Some(pw_fd)),
        fd_raw: AtomicI32::new(fd_raw),
        streams,
        restore_token: new_restore_token,
        closed,
        dbus_closed: AtomicBool::new(false),
        closed_reason,
        closed_task: Mutex::new(Some(closed_task)),
        tokio_handle: tokio::runtime::Handle::try_current().ok(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_cursor_mode_defaults_to_embedded_and_validates_inputs() {
        assert_eq!(parse_cursor_mode(None).unwrap(), CursorMode::EMBEDDED);
        assert_eq!(parse_cursor_mode(Some("")).unwrap(), CursorMode::EMBEDDED);
        assert_eq!(
            parse_cursor_mode(Some("embedded")).unwrap(),
            CursorMode::EMBEDDED
        );
        assert_eq!(
            parse_cursor_mode(Some("hidden")).unwrap(),
            CursorMode::HIDDEN
        );
        assert_eq!(
            parse_cursor_mode(Some("metadata")).unwrap(),
            CursorMode::METADATA
        );

        let err = parse_cursor_mode(Some("invalid")).unwrap_err();
        assert_eq!(err.code(), "PORTAL_ERROR");
    }

    #[test]
    fn formats_source_types_cleanly() {
        assert_eq!(format_source_type(Some(SourceType::MONITOR)), "monitor");
        assert_eq!(format_source_type(Some(SourceType::WINDOW)), "window");
        assert_eq!(format_source_type(Some(SourceType::VIRTUAL)), "virtual");
        assert_eq!(format_source_type(None), "unknown");
    }
}

