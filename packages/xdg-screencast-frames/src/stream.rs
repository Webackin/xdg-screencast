use std::cell::RefCell;
use std::collections::HashSet;
use std::io::Cursor;
use std::os::fd::{FromRawFd, OwnedFd};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, Once};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use libspa::buffer::{ChunkFlags, DataType};
use libspa::param::format::{FormatProperties, MediaSubtype, MediaType};
use libspa::param::format_utils;
use libspa::param::video::{VideoFormat, VideoInfoRaw};
use libspa::param::ParamType;
use libspa::pod::serialize::PodSerializer;
use libspa::pod::{object, property, Pod, Property, PropertyFlags, Value};
use libspa::utils::{Direction, Fraction, Rectangle, SpaTypes};
use pipewire as pw;
use pw::properties::properties;
use pw::stream::{StreamBox, StreamFlags, StreamListener, StreamState};
use tokio::sync::oneshot;

use crate::encoder::{validate_raw_frame, PixelFormat, RawFrame};
use crate::error::FrameCaptureError;

static PW_INIT: Once = Once::new();
pub const DEFAULT_CAPTURE_TIMEOUT: Duration = Duration::from_secs(5);
const TIMEOUT_POLL_INTERVAL: Duration = Duration::from_millis(100);

/// Safely duplicates a raw PipeWire remote file descriptor (`F_DUPFD_CLOEXEC`) so that
/// `xdg-screencast-frames` owns an independent FD without double-closing `PortalSession`'s FD.
pub fn dup_pipewire_fd(raw_fd: i32) -> Result<OwnedFd, FrameCaptureError> {
    if raw_fd < 0 {
        return Err(FrameCaptureError::StreamError(format!(
            "Invalid PipeWire file descriptor: {raw_fd}"
        )));
    }

    // Duplicate directly via `fcntl(F_DUPFD_CLOEXEC)` so invalid or closed raw FDs fail
    // cleanly with `EBADF` instead of violating `BorrowedFd::borrow_raw` preconditions.
    let dup_fd = unsafe { libc::fcntl(raw_fd, libc::F_DUPFD_CLOEXEC, 0) };
    if dup_fd < 0 {
        return Err(FrameCaptureError::StreamError(format!(
            "Failed to duplicate PipeWire file descriptor {raw_fd}: {}",
            std::io::Error::last_os_error()
        )));
    }

    // SAFETY: `fcntl(F_DUPFD_CLOEXEC)` returned a newly allocated, non-negative, owned FD.
    Ok(unsafe { OwnedFd::from_raw_fd(dup_fd) })
}

/// Validates that the stream list is non-empty and contains no duplicate PipeWire node IDs.
pub fn validate_unique_node_ids(node_ids: &[u32]) -> Result<(), FrameCaptureError> {
    if node_ids.is_empty() {
        return Err(FrameCaptureError::StreamError(
            "Cannot connect PipeWire streams: streams list is empty".into(),
        ));
    }

    let mut seen = HashSet::with_capacity(node_ids.len());
    for &node_id in node_ids {
        if !seen.insert(node_id) {
            return Err(FrameCaptureError::StreamError(format!(
                "Duplicate PipeWire stream nodeId {node_id}"
            )));
        }
    }

    Ok(())
}

/// Guards a C FFI callback against Rust unwinding across `libpipewire` boundaries,
/// which would otherwise abort the host process (`SIGABRT`).
fn guard_ffi_callback<F: FnOnce()>(
    pool: Option<&Rc<RefCell<StreamPool>>>,
    node_id: Option<u32>,
    f: F,
) {
    if catch_unwind(AssertUnwindSafe(f)).is_err() {
        if let Some(pool_rc) = pool {
            if let Ok(mut pool_mut) = pool_rc.try_borrow_mut() {
                let msg = "Internal panic inside PipeWire callback".to_string();
                if let Some(id) = node_id {
                    if let Some(slot) = pool_mut.slot_mut(id) {
                        slot.on_state_change(StreamLifecycleState::Error(msg));
                    }
                } else {
                    for slot in &mut pool_mut.slots {
                        slot.on_state_change(StreamLifecycleState::Error(msg.clone()));
                    }
                }
                pool_mut.try_resolve_pending();
            }
        }
    }
}

/// Lifecycle state of an individual PipeWire monitor stream.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StreamLifecycleState {
    Connecting,
    Paused,
    Streaming,
    Error(String),
    Closed,
}

impl StreamLifecycleState {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Connecting => "connecting",
            Self::Paused => "paused",
            Self::Streaming => "streaming",
            Self::Error(_) => "error",
            Self::Closed => "closed",
        }
    }

    pub fn error_message(&self) -> Option<&str> {
        match self {
            Self::Error(msg) => Some(msg.as_str()),
            _ => None,
        }
    }
}

/// Snapshot of a stream's live state exposed for diagnostics (`getStreamsStatus`).
#[derive(Debug, Clone)]
pub struct StreamStatusSnapshot {
    pub node_id: u32,
    pub state: StreamLifecycleState,
    pub has_valid_frame: bool,
    pub frame_count: u64,
    pub width: u32,
    pub height: u32,
}

/// Per-stream state machine tracking negotiated frames and lifecycle transitions.
#[derive(Debug, Clone)]
pub struct StreamFrameSlot {
    pub node_id: u32,
    pub state: StreamLifecycleState,
    pub last_valid_frame: Option<RawFrame>,
    pub frame_count: u64,
    pub width: u32,
    pub height: u32,
}

impl StreamFrameSlot {
    pub fn new(node_id: u32) -> Self {
        Self {
            node_id,
            state: StreamLifecycleState::Connecting,
            last_valid_frame: None,
            frame_count: 0,
            width: 0,
            height: 0,
        }
    }

    /// Updates stream lifecycle state, discarding any cached frame when errored or closed.
    pub fn on_state_change(&mut self, new_state: StreamLifecycleState) {
        if matches!(
            new_state,
            StreamLifecycleState::Error(_) | StreamLifecycleState::Closed
        ) {
            // Never allow stale frames to be served after revocation, closure, or error.
            self.last_valid_frame = None;
        }
        self.state = new_state;
    }

    /// Validates and records a newly captured CPU-readable frame.
    pub fn on_frame(&mut self, frame: RawFrame) -> Result<(), FrameCaptureError> {
        validate_raw_frame(&frame)?;
        self.width = frame.width;
        self.height = frame.height;
        self.frame_count += 1;
        self.last_valid_frame = Some(frame);
        Ok(())
    }

    /// Returns a frame only when the stream is actively `Streaming` and has delivered a valid frame.
    ///
    /// Supports damage-driven compositors (e.g. GNOME Wayland) where an active static monitor emits
    /// no new buffers while its pixels are unchanged, while strictly refusing black fallbacks or
    /// cached frames from paused, errored, or closed streams.
    pub fn snapshot_if_active(&self) -> Result<RawFrame, FrameCaptureError> {
        match &self.state {
            StreamLifecycleState::Closed => Err(FrameCaptureError::SessionClosed(format!(
                "PipeWire stream {} is closed",
                self.node_id
            ))),
            StreamLifecycleState::Error(msg) => Err(FrameCaptureError::StreamError(format!(
                "PipeWire stream {} entered error state: {}",
                self.node_id, msg
            ))),
            StreamLifecycleState::Paused => Err(FrameCaptureError::StreamError(format!(
                "PipeWire stream {} is paused",
                self.node_id
            ))),
            StreamLifecycleState::Connecting => Err(FrameCaptureError::StreamError(format!(
                "PipeWire stream {} is still connecting",
                self.node_id
            ))),
            StreamLifecycleState::Streaming => self.last_valid_frame.clone().ok_or_else(|| {
                FrameCaptureError::StreamError(format!(
                    "PipeWire stream {} is streaming but has not delivered a valid frame yet",
                    self.node_id
                ))
            }),
        }
    }

    pub fn to_status_snapshot(&self) -> StreamStatusSnapshot {
        StreamStatusSnapshot {
            node_id: self.node_id,
            state: self.state.clone(),
            has_valid_frame: self.last_valid_frame.is_some(),
            frame_count: self.frame_count,
            width: self.width,
            height: self.height,
        }
    }
}

/// Evaluates whether all expected monitor streams can produce valid active frames together.
pub fn evaluate_capture_batch(
    slots: &[StreamFrameSlot],
    expected_node_ids: &[u32],
) -> Result<Vec<(u32, RawFrame)>, FrameCaptureError> {
    let mut frames = Vec::with_capacity(expected_node_ids.len());
    let mut missing_node_ids = Vec::new();
    let mut reasons = Vec::new();

    for &node_id in expected_node_ids {
        match slots.iter().find(|s| s.node_id == node_id) {
            None => {
                missing_node_ids.push(node_id);
                reasons.push(format!("node {node_id}: stream not registered"));
            }
            Some(slot) => match slot.snapshot_if_active() {
                Ok(frame) => frames.push((node_id, frame)),
                Err(FrameCaptureError::SessionClosed(msg)) => {
                    return Err(FrameCaptureError::SessionClosed(msg));
                }
                Err(FrameCaptureError::StreamError(msg))
                    if matches!(slot.state, StreamLifecycleState::Error(_)) =>
                {
                    return Err(FrameCaptureError::StreamError(msg));
                }
                Err(err) => {
                    missing_node_ids.push(node_id);
                    reasons.push(format!("node {node_id}: {err}"));
                }
            },
        }
    }

    if !missing_node_ids.is_empty() {
        return Err(FrameCaptureError::StreamTimeout {
            expected: expected_node_ids.len(),
            captured: frames.len(),
            missing_node_ids,
            reason: reasons.join("; "),
        });
    }

    Ok(frames)
}

enum PwCommand {
    CaptureAll {
        reply: oneshot::Sender<Result<Vec<(u32, RawFrame)>, FrameCaptureError>>,
    },
    GetStatus {
        reply: oneshot::Sender<Vec<StreamStatusSnapshot>>,
    },
    NotifyPortalClosed {
        reason: Option<String>,
    },
    Shutdown {
        reply: oneshot::Sender<()>,
    },
}

struct PendingCapture {
    deadline: Instant,
    reply: oneshot::Sender<Result<Vec<(u32, RawFrame)>, FrameCaptureError>>,
}

struct StreamPool {
    expected_node_ids: Vec<u32>,
    slots: Vec<StreamFrameSlot>,
    pending_captures: Vec<PendingCapture>,
    portal_closed: Arc<AtomicBool>,
    portal_closed_reason: Arc<Mutex<Option<String>>>,
}

impl StreamPool {
    fn new(
        expected_node_ids: Vec<u32>,
        portal_closed: Arc<AtomicBool>,
        portal_closed_reason: Arc<Mutex<Option<String>>>,
    ) -> Self {
        let slots = expected_node_ids
            .iter()
            .copied()
            .map(StreamFrameSlot::new)
            .collect();
        Self {
            expected_node_ids,
            slots,
            pending_captures: Vec::new(),
            portal_closed,
            portal_closed_reason,
        }
    }

    fn slot_mut(&mut self, node_id: u32) -> Option<&mut StreamFrameSlot> {
        self.slots.iter_mut().find(|s| s.node_id == node_id)
    }

    fn closed_reason_text(&self) -> String {
        self.portal_closed_reason
            .lock()
            .ok()
            .and_then(|guard| guard.clone())
            .unwrap_or_else(|| "Portal session was closed or revoked".into())
    }

    fn try_resolve_pending(&mut self) {
        if self.pending_captures.is_empty() {
            return;
        }

        if self.portal_closed.load(Ordering::SeqCst) {
            let reason = self.closed_reason_text();
            for pending in self.pending_captures.drain(..) {
                let _ = pending
                    .reply
                    .send(Err(FrameCaptureError::SessionClosed(reason.clone())));
            }
            return;
        }

        // Fail immediately if any stream is permanently closed or errored.
        for slot in &self.slots {
            match &slot.state {
                StreamLifecycleState::Closed => {
                    let msg = format!("PipeWire stream {} is closed", slot.node_id);
                    for pending in self.pending_captures.drain(..) {
                        let _ = pending
                            .reply
                            .send(Err(FrameCaptureError::SessionClosed(msg.clone())));
                    }
                    return;
                }
                StreamLifecycleState::Error(msg) => {
                    let err = match evaluate_capture_batch(&self.slots, &self.expected_node_ids) {
                        Err(err) => err,
                        Ok(_) => FrameCaptureError::StreamError(format!(
                            "PipeWire stream {} entered error state: {}",
                            slot.node_id, msg
                        )),
                    };
                    for pending in self.pending_captures.drain(..) {
                        let _ = pending.reply.send(Err(err.clone()));
                    }
                    return;
                }
                _ => {}
            }
        }

        if let Ok(frames) = evaluate_capture_batch(&self.slots, &self.expected_node_ids) {
            for pending in self.pending_captures.drain(..) {
                let _ = pending.reply.send(Ok(frames.clone()));
            }
            return;
        }

        let now = Instant::now();
        let mut remaining = Vec::with_capacity(self.pending_captures.len());
        for pending in self.pending_captures.drain(..) {
            if now >= pending.deadline {
                match evaluate_capture_batch(&self.slots, &self.expected_node_ids) {
                    Ok(frames) => {
                        let _ = pending.reply.send(Ok(frames));
                    }
                    Err(err) => {
                        let _ = pending.reply.send(Err(err));
                    }
                }
            } else {
                remaining.push(pending);
            }
        }
        self.pending_captures = remaining;
    }

    fn fail_all_pending(&mut self, err: FrameCaptureError) {
        for pending in self.pending_captures.drain(..) {
            let _ = pending.reply.send(Err(err.clone()));
        }
    }
}

struct StreamUserData {
    node_id: u32,
    pool: Rc<RefCell<StreamPool>>,
    negotiated_format: Option<PixelFormat>,
    video_info: VideoInfoRaw,
}

struct ActiveStream<'c> {
    // Declared before `stream` so listener hook is unregistered before `pw_stream_destroy`.
    _listener: StreamListener<StreamUserData>,
    stream: StreamBox<'c>,
}

/// Manages persistent PipeWire monitor streams on a dedicated thread.
pub struct PipeWireManager {
    sender: pw::channel::Sender<PwCommand>,
    thread: Mutex<Option<JoinHandle<()>>>,
    portal_closed: Arc<AtomicBool>,
    portal_closed_reason: Arc<Mutex<Option<String>>>,
}

impl PipeWireManager {
    /// Spawns the dedicated PipeWire thread and connects persistent streams for each node ID.
    pub fn start(
        pw_fd: OwnedFd,
        node_ids: Vec<u32>,
        portal_closed: Arc<AtomicBool>,
        portal_closed_reason: Arc<Mutex<Option<String>>>,
        capture_timeout: Duration,
    ) -> Result<Self, FrameCaptureError> {
        validate_unique_node_ids(&node_ids)?;

        let (pw_sender, pw_receiver) = pw::channel::channel::<PwCommand>();
        let (init_tx, init_rx) = std::sync::mpsc::channel::<Result<(), FrameCaptureError>>();

        let closed_for_loop = Arc::clone(&portal_closed);
        let reason_for_loop = Arc::clone(&portal_closed_reason);

        let thread = thread::Builder::new()
            .name("xdg-screencast-pw".into())
            .spawn(move || {
                run_pipewire_loop(
                    pw_fd,
                    node_ids,
                    closed_for_loop,
                    reason_for_loop,
                    capture_timeout,
                    pw_receiver,
                    init_tx,
                );
            })
            .map_err(|e| {
                FrameCaptureError::StreamError(format!("Failed to spawn PipeWire thread: {e}"))
            })?;

        match init_rx.recv() {
            Ok(Ok(())) => Ok(Self {
                sender: pw_sender,
                thread: Mutex::new(Some(thread)),
                portal_closed,
                portal_closed_reason,
            }),
            Ok(Err(err)) => {
                let _ = thread.join();
                Err(err)
            }
            Err(_) => {
                let _ = thread.join();
                Err(FrameCaptureError::StreamError(
                    "PipeWire thread exited before completing initialization".into(),
                ))
            }
        }
    }

    /// Captures one valid active frame per authorized monitor stream.
    pub async fn capture_all(&self) -> Result<Vec<(u32, RawFrame)>, FrameCaptureError> {
        if self.portal_closed.load(Ordering::SeqCst) {
            let reason = self
                .portal_closed_reason
                .lock()
                .ok()
                .and_then(|g| g.clone())
                .unwrap_or_else(|| "Portal session was closed or revoked".into());
            return Err(FrameCaptureError::SessionClosed(reason));
        }

        let (reply_tx, reply_rx) = oneshot::channel();
        self.sender
            .send(PwCommand::CaptureAll { reply: reply_tx })
            .map_err(|_| {
                FrameCaptureError::SessionClosed("PipeWire thread is no longer running".into())
            })?;

        reply_rx.await.map_err(|_| {
            FrameCaptureError::SessionClosed(
                "PipeWire thread dropped capture request before replying".into(),
            )
        })?
    }

    /// Queries live stream statuses from the PipeWire thread.
    pub async fn get_status(&self) -> Result<Vec<StreamStatusSnapshot>, FrameCaptureError> {
        let (reply_tx, reply_rx) = oneshot::channel();
        self.sender
            .send(PwCommand::GetStatus { reply: reply_tx })
            .map_err(|_| {
                FrameCaptureError::SessionClosed("PipeWire thread is no longer running".into())
            })?;

        reply_rx.await.map_err(|_| {
            FrameCaptureError::SessionClosed(
                "PipeWire thread dropped status request before replying".into(),
            )
        })
    }

    /// Propagates portal closure/revocation immediately to fail pending and future captures.
    pub fn notify_portal_closed(&self, reason: Option<String>) {
        if let Some(ref r) = reason {
            if let Ok(mut guard) = self.portal_closed_reason.lock() {
                *guard = Some(r.clone());
            }
        }
        self.portal_closed.store(true, Ordering::SeqCst);
        let _ = self
            .sender
            .send(PwCommand::NotifyPortalClosed { reason });
    }

    /// Gracefully shuts down all PipeWire streams and joins the worker thread. Idempotent.
    pub fn shutdown(&self) {
        let handle = self.thread.lock().ok().and_then(|mut guard| guard.take());
        if let Some(handle) = handle {
            let (reply_tx, reply_rx) = oneshot::channel();
            if self
                .sender
                .send(PwCommand::Shutdown { reply: reply_tx })
                .is_ok()
            {
                let _ = reply_rx.blocking_recv();
            }
            let _ = handle.join();
        }
    }
}

impl Drop for PipeWireManager {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn run_pipewire_loop(
    pw_fd: OwnedFd,
    node_ids: Vec<u32>,
    portal_closed: Arc<AtomicBool>,
    portal_closed_reason: Arc<Mutex<Option<String>>>,
    capture_timeout: Duration,
    pw_receiver: pw::channel::Receiver<PwCommand>,
    init_tx: std::sync::mpsc::Sender<Result<(), FrameCaptureError>>,
) {
    PW_INIT.call_once(|| {
        pw::init();
    });

    let mainloop = match pw::main_loop::MainLoopRc::new(None) {
        Ok(ml) => ml,
        Err(e) => {
            let _ = init_tx.send(Err(FrameCaptureError::StreamError(format!(
                "Failed to create PipeWire mainloop: {e}"
            ))));
            return;
        }
    };

    let context = match pw::context::ContextRc::new(&mainloop, None) {
        Ok(ctx) => ctx,
        Err(e) => {
            let _ = init_tx.send(Err(FrameCaptureError::StreamError(format!(
                "Failed to create PipeWire context: {e}"
            ))));
            return;
        }
    };

    let core = match context.connect_fd_rc(pw_fd, None) {
        Ok(core) => core,
        Err(e) => {
            let _ = init_tx.send(Err(FrameCaptureError::StreamError(format!(
                "Failed to connect PipeWire FD: {e}"
            ))));
            return;
        }
    };

    let pool = Rc::new(RefCell::new(StreamPool::new(
        node_ids.clone(),
        Arc::clone(&portal_closed),
        Arc::clone(&portal_closed_reason),
    )));

    let mut active_streams: Vec<ActiveStream<'_>> = Vec::with_capacity(node_ids.len());

    let enum_format_bytes = match build_enum_format_pod() {
        Ok(bytes) => bytes,
        Err(err) => {
            let _ = init_tx.send(Err(err));
            return;
        }
    };

    let Some(enum_format_pod) = Pod::from_bytes(&enum_format_bytes) else {
        let _ = init_tx.send(Err(FrameCaptureError::StreamError(
            "Failed to parse serialized EnumFormat SPA pod".into(),
        )));
        return;
    };

    for node_id in node_ids {
        match create_and_connect_stream(&core, node_id, Rc::clone(&pool), enum_format_pod) {
            Ok(active) => active_streams.push(active),
            Err(err) => {
                let _ = init_tx.send(Err(err));
                return;
            }
        }
    }

    let _timeout_timer = {
        let pool = Rc::clone(&pool);
        let timer = mainloop.loop_().add_timer(move |_| {
            let pool_rc = Rc::clone(&pool);
            guard_ffi_callback(Some(&pool_rc), None, || {
                if let Ok(mut pool_mut) = pool.try_borrow_mut() {
                    pool_mut.try_resolve_pending();
                }
            });
        });
        timer.update_timer(Some(TIMEOUT_POLL_INTERVAL), Some(TIMEOUT_POLL_INTERVAL));
        timer
    };

    let _cmd_receiver = pw_receiver.attach(mainloop.loop_(), {
        let mainloop = mainloop.clone();
        let pool = Rc::clone(&pool);
        let portal_closed = Arc::clone(&portal_closed);
        move |cmd| {
            let pool_rc = Rc::clone(&pool);
            guard_ffi_callback(Some(&pool_rc), None, || match cmd {
                PwCommand::CaptureAll { reply } => {
                    if portal_closed.load(Ordering::SeqCst) {
                        let reason = pool
                            .try_borrow()
                            .map(|p| p.closed_reason_text())
                            .unwrap_or_else(|_| "Portal session was closed or revoked".into());
                        let _ = reply.send(Err(FrameCaptureError::SessionClosed(reason)));
                        return;
                    }

                    let Ok(mut pool_mut) = pool.try_borrow_mut() else {
                        let _ = reply.send(Err(FrameCaptureError::StreamError(
                            "PipeWire stream pool is temporarily busy".into(),
                        )));
                        return;
                    };
                    match evaluate_capture_batch(&pool_mut.slots, &pool_mut.expected_node_ids) {
                        Ok(frames) => {
                            let _ = reply.send(Ok(frames));
                        }
                        Err(FrameCaptureError::SessionClosed(msg)) => {
                            let _ = reply.send(Err(FrameCaptureError::SessionClosed(msg)));
                        }
                        Err(FrameCaptureError::StreamError(msg)) => {
                            let _ = reply.send(Err(FrameCaptureError::StreamError(msg)));
                        }
                        Err(other_err) => {
                            let has_errored = pool_mut
                                .slots
                                .iter()
                                .any(|s| matches!(s.state, StreamLifecycleState::Error(_)));
                            if has_errored {
                                let _ = reply.send(Err(other_err));
                            } else {
                                pool_mut.pending_captures.push(PendingCapture {
                                    deadline: Instant::now() + capture_timeout,
                                    reply,
                                });
                            }
                        }
                    }
                }
                PwCommand::GetStatus { reply } => {
                    if let Ok(pool_ref) = pool.try_borrow() {
                        let statuses = pool_ref
                            .slots
                            .iter()
                            .map(StreamFrameSlot::to_status_snapshot)
                            .collect();
                        let _ = reply.send(statuses);
                    }
                }
                PwCommand::NotifyPortalClosed { reason } => {
                    if let Ok(mut pool_mut) = pool.try_borrow_mut() {
                        if let Some(r) = reason {
                            if let Ok(mut guard) = pool_mut.portal_closed_reason.lock() {
                                *guard = Some(r);
                            }
                        }
                        pool_mut.portal_closed.store(true, Ordering::SeqCst);
                        for slot in &mut pool_mut.slots {
                            slot.on_state_change(StreamLifecycleState::Closed);
                        }
                        pool_mut.try_resolve_pending();
                    }
                }
                PwCommand::Shutdown { reply } => {
                    if let Ok(mut pool_mut) = pool.try_borrow_mut() {
                        for slot in &mut pool_mut.slots {
                            slot.on_state_change(StreamLifecycleState::Closed);
                        }
                        pool_mut.fail_all_pending(FrameCaptureError::SessionClosed(
                            "Session stopped by caller".into(),
                        ));
                    }
                    let _ = reply.send(());
                    mainloop.quit();
                }
            });
        }
    });

    if init_tx.send(Ok(())).is_err() {
        return;
    }

    mainloop.run();

    for active in &active_streams {
        let _ = active.stream.disconnect();
    }
    drop(active_streams);
}

fn create_and_connect_stream<'c>(
    core: &'c pw::core::Core,
    node_id: u32,
    pool: Rc<RefCell<StreamPool>>,
    enum_format_pod: &Pod,
) -> Result<ActiveStream<'c>, FrameCaptureError> {
    let props = properties! {
        *pw::keys::MEDIA_TYPE => "Video",
        *pw::keys::MEDIA_CATEGORY => "Capture",
        *pw::keys::MEDIA_ROLE => "Screen",
    };

    let stream = StreamBox::new(core, &format!("xdg-screencast-frames-{node_id}"), props)
        .map_err(|e| {
            FrameCaptureError::StreamError(format!(
                "Failed to create PipeWire stream {node_id}: {e}"
            ))
        })?;

    let user_data = StreamUserData {
        node_id,
        pool,
        negotiated_format: None,
        video_info: VideoInfoRaw::new(),
    };

    let listener = stream
        .add_local_listener_with_user_data(user_data)
        .state_changed(|_, data, _old, new_state| {
            let pool_rc = Rc::clone(&data.pool);
            let stream_node_id = data.node_id;
            guard_ffi_callback(Some(&pool_rc), Some(stream_node_id), || {
                let mapped = match new_state {
                    StreamState::Unconnected => StreamLifecycleState::Closed,
                    StreamState::Connecting => StreamLifecycleState::Connecting,
                    StreamState::Paused => StreamLifecycleState::Paused,
                    StreamState::Streaming => StreamLifecycleState::Streaming,
                    StreamState::Error(msg) => StreamLifecycleState::Error(msg),
                };
                if let Ok(mut pool) = data.pool.try_borrow_mut() {
                    if let Some(slot) = pool.slot_mut(data.node_id) {
                        slot.on_state_change(mapped);
                    }
                    pool.try_resolve_pending();
                }
            });
        })
        .param_changed(|stream, data, id, param| {
            let pool_rc = Rc::clone(&data.pool);
            let stream_node_id = data.node_id;
            guard_ffi_callback(Some(&pool_rc), Some(stream_node_id), || {
                if id != ParamType::Format.as_raw() {
                    return;
                }
                let Some(param) = param else {
                    data.negotiated_format = None;
                    data.video_info = VideoInfoRaw::new();
                    return;
                };

                let Ok((media_type, media_subtype)) = format_utils::parse_format(param) else {
                    return;
                };
                if media_type != MediaType::Video || media_subtype != MediaSubtype::Raw {
                    return;
                }

                let mut info = VideoInfoRaw::new();
                if info.parse(param).is_err() {
                    return;
                }

                let Some(pixel_format) = PixelFormat::from_spa_video_format(info.format()) else {
                    if let Ok(mut pool) = data.pool.try_borrow_mut() {
                        if let Some(slot) = pool.slot_mut(data.node_id) {
                            slot.on_state_change(StreamLifecycleState::Error(format!(
                                "Unsupported negotiated PipeWire pixel format: {:?}",
                                info.format()
                            )));
                        }
                        pool.try_resolve_pending();
                    }
                    return;
                };

                data.negotiated_format = Some(pixel_format);
                data.video_info = info;

                // Request CPU-mappable buffers (MemPtr / MemFd) to avoid opaque DMA-BUF frames.
                if let Ok(buf_bytes) = build_buffers_pod() {
                    if let Some(buf_pod) = Pod::from_bytes(&buf_bytes) {
                        let _ = stream.update_params(&mut [buf_pod]);
                    }
                }
            });
        })
        .process(|stream, data| {
            let pool_rc = Rc::clone(&data.pool);
            let stream_node_id = data.node_id;
            guard_ffi_callback(Some(&pool_rc), Some(stream_node_id), || {
                let Some(format) = data.negotiated_format else {
                    while stream.dequeue_buffer().is_some() {}
                    return;
                };

                let width = data.video_info.size().width;
                let height = data.video_info.size().height;
                if width == 0 || height == 0 {
                    while stream.dequeue_buffer().is_some() {}
                    return;
                }

                // Drain queued buffers so we keep the freshest frame from the compositor.
                let mut latest_frame: Option<RawFrame> = None;
                while let Some(mut buffer) = stream.dequeue_buffer() {
                    if let Some(frame) = extract_cpu_frame(&mut buffer, width, height, format) {
                        latest_frame = Some(frame);
                    }
                }

                if let Some(frame) = latest_frame {
                    if let Ok(mut pool) = data.pool.try_borrow_mut() {
                        if let Some(slot) = pool.slot_mut(data.node_id) {
                            if let Err(err) = slot.on_frame(frame) {
                                slot.on_state_change(StreamLifecycleState::Error(err.to_string()));
                            }
                        }
                        pool.try_resolve_pending();
                    }
                }
            });
        })
        .register()
        .map_err(|e| {
            FrameCaptureError::StreamError(format!(
                "Failed to register listener for stream {node_id}: {e}"
            ))
        })?;

    stream
        .connect(
            Direction::Input,
            Some(node_id),
            StreamFlags::AUTOCONNECT | StreamFlags::MAP_BUFFERS,
            &mut [enum_format_pod],
        )
        .map_err(|e| {
            FrameCaptureError::StreamError(format!("Failed to connect stream {node_id}: {e}"))
        })?;

    Ok(ActiveStream {
        _listener: listener,
        stream,
    })
}

fn extract_cpu_frame(
    buffer: &mut pw::buffer::Buffer<'_>,
    width: u32,
    height: u32,
    format: PixelFormat,
) -> Option<RawFrame> {
    for data in buffer.datas_mut() {
        let dtype = data.type_();
        if dtype != DataType::MemPtr && dtype != DataType::MemFd {
            continue;
        }

        let chunk = data.chunk();
        if chunk.flags().contains(ChunkFlags::CORRUPTED) {
            continue;
        }

        let size = chunk.size() as usize;
        if size == 0 {
            continue;
        }

        let offset = chunk.offset() as usize;
        let raw_stride = chunk.stride();
        let stride = if raw_stride > 0 {
            raw_stride as u32
        } else {
            width.saturating_mul(4)
        };

        let Some(slice) = data.data() else {
            continue;
        };

        let Some(end) = offset.checked_add(size) else {
            continue;
        };
        if end > slice.len() {
            continue;
        }

        let frame = RawFrame {
            width,
            height,
            stride,
            format,
            data: slice[offset..end].to_vec(),
        };

        if validate_raw_frame(&frame).is_ok() {
            return Some(frame);
        }
    }

    None
}

fn build_enum_format_pod() -> Result<Vec<u8>, FrameCaptureError> {
    let obj = Value::Object(object! {
        SpaTypes::ObjectParamFormat,
        ParamType::EnumFormat,
        property!(FormatProperties::MediaType, Id, MediaType::Video),
        property!(FormatProperties::MediaSubtype, Id, MediaSubtype::Raw),
        property!(
            FormatProperties::VideoFormat,
            Choice,
            Enum,
            Id,
            VideoFormat::BGRx,
            VideoFormat::BGRx,
            VideoFormat::BGRA,
            VideoFormat::RGBx,
            VideoFormat::RGBA,
        ),
        property!(
            FormatProperties::VideoSize,
            Choice,
            Range,
            Rectangle,
            Rectangle { width: 1920, height: 1080 },
            Rectangle { width: 1, height: 1 },
            Rectangle { width: 16384, height: 16384 }
        ),
        property!(
            FormatProperties::VideoFramerate,
            Choice,
            Range,
            Fraction,
            Fraction { num: 30, denom: 1 },
            Fraction { num: 0, denom: 1 },
            Fraction { num: 240, denom: 1 }
        ),
    });

    let mut buf = Cursor::new(Vec::new());
    PodSerializer::serialize(&mut buf, &obj).map_err(|e| {
        FrameCaptureError::StreamError(format!("Failed to serialize EnumFormat pod: {e:?}"))
    })?;
    Ok(buf.into_inner())
}

fn build_buffers_pod() -> Result<Vec<u8>, FrameCaptureError> {
    let data_type_mask =
        (1i32 << DataType::MemPtr.as_raw()) | (1i32 << DataType::MemFd.as_raw());

    let obj = Value::Object(libspa::pod::Object {
        type_: SpaTypes::ObjectParamBuffers.as_raw(),
        id: ParamType::Buffers.as_raw(),
        properties: vec![Property {
            key: libspa::sys::SPA_PARAM_BUFFERS_dataType,
            flags: PropertyFlags::empty(),
            value: Value::Int(data_type_mask),
        }],
    });

    let mut buf = Cursor::new(Vec::new());
    PodSerializer::serialize(&mut buf, &obj).map_err(|e| {
        FrameCaptureError::StreamError(format!("Failed to serialize Buffers pod: {e:?}"))
    })?;
    Ok(buf.into_inner())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_frame(marker: u8) -> RawFrame {
        RawFrame {
            width: 2,
            height: 2,
            stride: 8,
            format: PixelFormat::Bgrx,
            data: vec![marker; 16],
        }
    }

    #[test]
    fn dup_pipewire_fd_rejects_invalid_descriptors() {
        let neg = dup_pipewire_fd(-1).unwrap_err();
        assert_eq!(neg.code(), "STREAM_ERROR");

        let bad = dup_pipewire_fd(999_999).unwrap_err();
        assert_eq!(bad.code(), "STREAM_ERROR");
    }

    #[test]
    fn damage_driven_active_stream_reuses_last_valid_frame() {
        let mut primary = StreamFrameSlot::new(10);
        let mut secondary = StreamFrameSlot::new(20);

        primary.on_state_change(StreamLifecycleState::Streaming);
        secondary.on_state_change(StreamLifecycleState::Streaming);

        primary.on_frame(sample_frame(1)).unwrap();
        secondary.on_frame(sample_frame(2)).unwrap();

        // Simulate primary receiving new damage while secondary stays idle (no new buffer emitted)
        primary.on_frame(sample_frame(3)).unwrap();

        let batch = evaluate_capture_batch(&[primary, secondary], &[10, 20]).unwrap();
        assert_eq!(batch.len(), 2);
        assert_eq!(batch[0].0, 10);
        assert_eq!(batch[0].1.data[0], 3);
        assert_eq!(batch[1].0, 20);
        assert_eq!(batch[1].1.data[0], 2);
    }

    #[test]
    fn refuses_cached_frame_when_stream_closed_errored_or_paused() {
        let mut slot = StreamFrameSlot::new(10);
        slot.on_state_change(StreamLifecycleState::Streaming);
        slot.on_frame(sample_frame(42)).unwrap();
        assert!(slot.snapshot_if_active().is_ok());

        slot.on_state_change(StreamLifecycleState::Paused);
        assert!(matches!(
            slot.snapshot_if_active(),
            Err(FrameCaptureError::StreamError(_))
        ));

        slot.on_state_change(StreamLifecycleState::Error("disconnected".into()));
        assert!(slot.last_valid_frame.is_none());
        assert!(matches!(
            slot.snapshot_if_active(),
            Err(FrameCaptureError::StreamError(_))
        ));

        let mut closed_slot = StreamFrameSlot::new(11);
        closed_slot.on_state_change(StreamLifecycleState::Streaming);
        closed_slot.on_frame(sample_frame(7)).unwrap();
        closed_slot.on_state_change(StreamLifecycleState::Closed);
        assert!(closed_slot.last_valid_frame.is_none());
        assert!(matches!(
            closed_slot.snapshot_if_active(),
            Err(FrameCaptureError::SessionClosed(_))
        ));
    }

    #[test]
    fn refuses_black_fallback_when_stream_never_delivered_valid_frame() {
        let mut slot = StreamFrameSlot::new(99);
        slot.on_state_change(StreamLifecycleState::Streaming);
        assert!(matches!(
            slot.snapshot_if_active(),
            Err(FrameCaptureError::StreamError(_))
        ));
    }

    #[test]
    fn incomplete_monitor_capture_reports_stream_timeout() {
        let mut s1 = StreamFrameSlot::new(100);
        s1.on_state_change(StreamLifecycleState::Streaming);
        s1.on_frame(sample_frame(5)).unwrap();

        let mut s2 = StreamFrameSlot::new(200);
        s2.on_state_change(StreamLifecycleState::Streaming);
        // s2 never received a valid frame

        let err = evaluate_capture_batch(&[s1, s2], &[100, 200]).unwrap_err();
        assert_eq!(err.code(), "STREAM_TIMEOUT");
        match err {
            FrameCaptureError::StreamTimeout {
                expected,
                captured,
                missing_node_ids,
                ..
            } => {
                assert_eq!(expected, 2);
                assert_eq!(captured, 1);
                assert_eq!(missing_node_ids, vec![200]);
            }
            other => panic!("unexpected error variant: {other:?}"),
        }
    }

    #[test]
    fn error_state_reports_stream_error() {
        let mut s1 = StreamFrameSlot::new(100);
        s1.on_state_change(StreamLifecycleState::Streaming);
        s1.on_frame(sample_frame(5)).unwrap();

        let mut s2 = StreamFrameSlot::new(200);
        s2.on_state_change(StreamLifecycleState::Error("fatal format error".into()));

        let err = evaluate_capture_batch(&[s1, s2], &[100, 200]).unwrap_err();
        assert_eq!(err.code(), "STREAM_ERROR");
        assert!(matches!(err, FrameCaptureError::StreamError(_)));
    }

    #[test]
    fn guard_ffi_callback_catches_panic_and_marks_stream_error() {
        let pool = Rc::new(RefCell::new(StreamPool::new(
            vec![77],
            Arc::new(AtomicBool::new(false)),
            Arc::new(Mutex::new(None)),
        )));
        let (reply_tx, mut reply_rx) = oneshot::channel();
        pool.borrow_mut().pending_captures.push(PendingCapture {
            deadline: Instant::now() + Duration::from_secs(5),
            reply: reply_tx,
        });

        let pool_rc = Rc::clone(&pool);
        guard_ffi_callback(Some(&pool_rc), Some(77), || {
            panic!("simulated panic in C FFI callback");
        });

        let pool_ref = pool.borrow();
        assert!(matches!(
            pool_ref.slots[0].state,
            StreamLifecycleState::Error(_)
        ));
        let capture_err = reply_rx.try_recv().unwrap().unwrap_err();
        assert_eq!(capture_err.code(), "STREAM_ERROR");
    }

    #[test]
    fn validate_unique_node_ids_rejects_empty_and_duplicates() {
        let empty = validate_unique_node_ids(&[]).unwrap_err();
        assert_eq!(empty.code(), "STREAM_ERROR");

        let dup = validate_unique_node_ids(&[10, 20, 10]).unwrap_err();
        assert_eq!(dup.code(), "STREAM_ERROR");

        assert!(validate_unique_node_ids(&[10, 20, 30]).is_ok());
    }

    #[test]
    fn dynamic_resolution_change_updates_slot_and_encodes_cleanly() {
        let mut slot = StreamFrameSlot::new(55);
        slot.on_state_change(StreamLifecycleState::Streaming);

        slot.on_frame(sample_frame(9)).unwrap();
        assert_eq!(slot.width, 2);
        assert_eq!(slot.height, 2);
        let first_png = crate::encoder::encode_png(&slot.snapshot_if_active().unwrap()).unwrap();
        assert_eq!(&first_png[..8], b"\x89PNG\r\n\x1a\n");

        // Resize to 4x3 with padded stride 20 (16 pixel bytes + 4 padding bytes per row)
        let resized = RawFrame {
            width: 4,
            height: 3,
            stride: 20,
            format: PixelFormat::Bgra,
            data: vec![200; 60],
        };
        slot.on_frame(resized).unwrap();
        assert_eq!(slot.width, 4);
        assert_eq!(slot.height, 3);
        assert_eq!(slot.frame_count, 2);
        let second_png = crate::encoder::encode_png(&slot.snapshot_if_active().unwrap()).unwrap();
        assert_eq!(&second_png[..8], b"\x89PNG\r\n\x1a\n");
    }

    #[test]
    fn damage_driven_static_monitor_survives_repeated_captures() {
        let mut primary = StreamFrameSlot::new(1);
        let mut static_secondary = StreamFrameSlot::new(2);
        primary.on_state_change(StreamLifecycleState::Streaming);
        static_secondary.on_state_change(StreamLifecycleState::Streaming);

        primary.on_frame(sample_frame(1)).unwrap();
        static_secondary.on_frame(sample_frame(99)).unwrap();

        for tick in 2..=10u8 {
            primary.on_frame(sample_frame(tick)).unwrap();
            let batch = evaluate_capture_batch(
                &[primary.clone(), static_secondary.clone()],
                &[1, 2],
            )
            .unwrap();
            assert_eq!(batch[0].1.data[0], tick);
            assert_eq!(batch[1].1.data[0], 99);
            assert_eq!(static_secondary.frame_count, 1);
        }
    }
}

