mod encoder;
mod error;
mod stream;

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use napi::bindgen_prelude::Buffer;
use napi_derive::napi;

use crate::encoder::encode_png;
use crate::error::FrameCaptureError;
use crate::stream::{
    dup_pipewire_fd, PipeWireManager, StreamStatusSnapshot, DEFAULT_CAPTURE_TIMEOUT,
};

#[napi(object)]
#[derive(Debug, Clone)]
pub struct StreamDescriptor {
    pub node_id: u32,
    pub x: Option<i32>,
    pub y: Option<i32>,
    pub width: Option<i32>,
    pub height: Option<i32>,
    pub source_type: Option<String>,
    pub id: Option<String>,
    pub pipewire_serial: Option<i64>,
}

#[napi(object)]
#[derive(Debug, Clone, Default)]
pub struct ConnectOptions {
    /// Capture timeout in milliseconds while waiting for initial/active frames (defaults to 5000).
    pub capture_timeout_ms: Option<u32>,
}

#[napi(object)]
pub struct MonitorFrame {
    pub node_id: u32,
    pub x: Option<i32>,
    pub y: Option<i32>,
    pub width: u32,
    pub height: u32,
    pub source_type: String,
    /// In-memory PNG-encoded frame buffer (RGBA, 8-bit).
    pub png: Buffer,
}

#[napi(object)]
#[derive(Debug, Clone)]
pub struct StreamStatus {
    pub node_id: u32,
    pub state: String,
    pub has_valid_frame: bool,
    pub frame_count: i64,
    pub width: u32,
    pub height: u32,
    pub error: Option<String>,
}

impl From<StreamStatusSnapshot> for StreamStatus {
    fn from(snap: StreamStatusSnapshot) -> Self {
        let error = snap.state.error_message().map(ToOwned::to_owned);
        Self {
            node_id: snap.node_id,
            state: snap.state.as_str().to_string(),
            has_valid_frame: snap.has_valid_frame,
            frame_count: i64::try_from(snap.frame_count).unwrap_or(i64::MAX),
            width: snap.width,
            height: snap.height,
            error,
        }
    }
}

/// Active PipeWire multi-monitor capture handle connected to a portal PipeWire remote FD.
#[napi]
pub struct PipeWireCapture {
    manager: Arc<PipeWireManager>,
    meta_by_id: Arc<HashMap<u32, StreamDescriptor>>,
    closed: Arc<AtomicBool>,
    closed_reason: Arc<Mutex<Option<String>>>,
}

#[napi]
impl PipeWireCapture {
    /// Captures one in-memory PNG-encoded frame per authorized monitor stream.
    #[napi]
    pub async fn capture_monitors(&self) -> napi::Result<Vec<MonitorFrame>> {
        if self.closed.load(Ordering::SeqCst) {
            let reason = self
                .closed_reason
                .lock()
                .ok()
                .and_then(|g| g.clone())
                .unwrap_or_else(|| "PipeWire capture session is closed".into());
            return Err(FrameCaptureError::SessionClosed(reason).into());
        }

        let raw_frames = self.manager.capture_all().await?;
        let meta_by_id = Arc::clone(&self.meta_by_id);

        let encoded =
            tokio::task::spawn_blocking(move || -> Result<Vec<MonitorFrame>, FrameCaptureError> {
                let mut results = Vec::with_capacity(raw_frames.len());
                for (node_id, frame) in raw_frames {
                    let png_bytes = encode_png(&frame)?;
                    let meta = meta_by_id.get(&node_id);
                    results.push(MonitorFrame {
                        node_id,
                        x: meta.and_then(|m| m.x),
                        y: meta.and_then(|m| m.y),
                        width: frame.width,
                        height: frame.height,
                        source_type: meta
                            .and_then(|m| m.source_type.clone())
                            .unwrap_or_else(|| "monitor".to_string()),
                        png: Buffer::from(png_bytes),
                    });
                }
                Ok(results)
            })
            .await
            .map_err(|e| {
                FrameCaptureError::EncodingError(format!("PNG encoding worker panicked: {e}"))
            })??;

        Ok(encoded)
    }

    /// Returns the live status of all connected PipeWire monitor streams.
    #[napi]
    pub async fn get_streams_status(&self) -> napi::Result<Vec<StreamStatus>> {
        if self.closed.load(Ordering::SeqCst) {
            return Ok(Vec::new());
        }

        match self.manager.get_status().await {
            Ok(snapshots) => Ok(snapshots.into_iter().map(StreamStatus::from).collect()),
            Err(_) => Ok(Vec::new()),
        }
    }

    /// Notifies the PipeWire capture handle that the underlying portal session closed or was revoked.
    #[napi]
    pub fn notify_portal_closed(&self, reason: Option<String>) {
        self.manager.notify_portal_closed(reason);
    }

    /// Whether the capture handle has been closed or notified of portal closure.
    #[napi(getter)]
    pub fn is_closed(&self) -> bool {
        self.closed.load(Ordering::SeqCst)
    }

    /// Gracefully disconnects all PipeWire streams and stops the worker thread. Idempotent.
    #[napi]
    pub async fn close(&self) -> napi::Result<()> {
        if !self.closed.swap(true, Ordering::SeqCst) {
            if let Ok(mut guard) = self.closed_reason.lock() {
                if guard.is_none() {
                    *guard = Some("Capture session closed by caller".into());
                }
            }
        }

        let manager = Arc::clone(&self.manager);
        let _ = tokio::task::spawn_blocking(move || {
            manager.shutdown();
        })
        .await;

        Ok(())
    }
}

/// Connects persistent PipeWire capture streams using the PipeWire remote FD and stream metadata
/// obtained from `xdg-screencast`'s `openSession()`.
#[napi]
pub fn connect_streams(
    fd: i32,
    streams: Vec<StreamDescriptor>,
    options: Option<ConnectOptions>,
) -> napi::Result<PipeWireCapture> {
    if streams.is_empty() {
        return Err(FrameCaptureError::StreamError(
            "Cannot connect PipeWire streams: streams list is empty".into(),
        )
        .into());
    }

    let capture_timeout = match options.and_then(|o| o.capture_timeout_ms) {
        Some(0) => {
            return Err(
                FrameCaptureError::StreamError("captureTimeoutMs must be greater than 0".into())
                    .into(),
            )
        }
        Some(ms) => Duration::from_millis(u64::from(ms)),
        None => DEFAULT_CAPTURE_TIMEOUT,
    };

    let owned_fd = dup_pipewire_fd(fd)?;
    let node_ids: Vec<u32> = streams.iter().map(|s| s.node_id).collect();
    let meta_by_id: HashMap<u32, StreamDescriptor> =
        streams.into_iter().map(|s| (s.node_id, s)).collect();

    let closed = Arc::new(AtomicBool::new(false));
    let closed_reason = Arc::new(Mutex::new(None));

    let manager = PipeWireManager::start(
        owned_fd,
        node_ids,
        Arc::clone(&closed),
        Arc::clone(&closed_reason),
        capture_timeout,
    )?;

    Ok(PipeWireCapture {
        manager: Arc::new(manager),
        meta_by_id: Arc::new(meta_by_id),
        closed,
        closed_reason,
    })
}

