'use strict';

const { openSession } = require('xdg-screencast');
const { connectStreams, PipeWireCapture } = require('./binding.js');

/**
 * High-level Wayland ScreenCast session combining `xdg-screencast` (D-Bus portal)
 * and `xdg-screencast-frames` (PipeWire multi-monitor capture + PNG encoding).
 */
class ScreencastSession {
  #portal;
  #capture;
  #closed = false;

  constructor(portal, capture) {
    this.#portal = portal;
    this.#capture = capture;
  }

  /** PipeWire remote file descriptor, or `-1` once closed. */
  get fd() {
    return this.#portal.fd;
  }

  /** Authorized monitor stream metadata returned by the ScreenCast portal. */
  get streams() {
    return this.#portal.streams;
  }

  /** Portal restore token (`PersistMode::ExplicitlyRevoked`), if provided. */
  get restoreToken() {
    return this.#portal.restoreToken;
  }

  /** Whether either the portal session or PipeWire capture has been closed/revoked. */
  get isClosed() {
    return this.#closed || this.#portal.isClosed || this.#capture.isClosed;
  }

  /** Recorded D-Bus `Closed` signal reason, if any. */
  get closedReason() {
    return this.#portal.closedReason;
  }

  #syncPortalClosure() {
    if (this.#portal.isClosed) {
      const reason =
        this.#portal.closedReason || 'Portal session closed or revoked';
      this.#capture.notifyPortalClosed(reason);
      return reason;
    }
    return undefined;
  }

  /** Captures one in-memory PNG-encoded frame per authorized active monitor stream. */
  async captureMonitors() {
    if (this.#closed) {
      throw new Error('[SESSION_CLOSED] Screencast session is closed');
    }

    const closedReason = this.#syncPortalClosure();
    if (closedReason !== undefined) {
      throw new Error(`[SESSION_CLOSED] ${closedReason}`);
    }

    try {
      const frames = await this.#capture.captureMonitors();
      const postCaptureClosedReason = this.#syncPortalClosure();
      if (postCaptureClosedReason !== undefined) {
        throw new Error(`[SESSION_CLOSED] ${postCaptureClosedReason}`);
      }
      return frames;
    } catch (err) {
      const postFailureClosedReason = this.#syncPortalClosure();
      if (postFailureClosedReason !== undefined) {
        throw new Error(`[SESSION_CLOSED] ${postFailureClosedReason}`);
      }
      throw err;
    }
  }

  /** Returns the combined state of the portal session and all PipeWire monitor streams. */
  async getStatus() {
    this.#syncPortalClosure();
    const portalStatus = this.#portal.getStatus();
    const closed =
      this.#closed || portalStatus.portalClosed || this.#capture.isClosed;
    const streams = closed ? [] : await this.#capture.getStreamsStatus();

    return {
      active: !closed && portalStatus.active,
      portalClosed: portalStatus.portalClosed,
      closedReason: portalStatus.closedReason,
      restoreToken: portalStatus.restoreToken,
      streams,
    };
  }

  /** Disconnects PipeWire streams and closes the ScreenCast portal session. Idempotent. */
  async close() {
    this.#closed = true;
    let captureError;
    try {
      await this.#capture.close();
    } catch (err) {
      captureError = err;
    }
    await this.#portal.close();
    if (captureError !== undefined) {
      throw captureError;
    }
  }
}

/**
 * Opens an XDG Desktop Portal ScreenCast session and connects persistent PipeWire streams.
 */
async function createScreencastSession(options) {
  const opts = options || {};
  const portal = await openSession({
    restoreToken: opts.restoreToken,
    multiple: opts.multiple,
    cursorMode: opts.cursorMode,
  });

  try {
    const connectOpts =
      opts.captureTimeoutMs !== undefined
        ? { captureTimeoutMs: opts.captureTimeoutMs }
        : undefined;
    const capture = connectStreams(portal.fd, portal.streams, connectOpts);
    return new ScreencastSession(portal, capture);
  } catch (err) {
    await portal.close().catch(() => {});
    throw err;
  }
}

let activeSession = null;
let sessionGeneration = 0;
let sessionTransition = Promise.resolve();
let activeClosePromise = null;

function enqueueSessionTransition(fn) {
  const next = sessionTransition.then(fn, fn);
  sessionTransition = next.catch(() => {});
  return next;
}

async function closeActiveSession(session) {
  const closing = session.close();
  activeClosePromise = closing;
  try {
    await closing;
  } finally {
    if (activeClosePromise === closing) {
      activeClosePromise = null;
    }
  }
}

/**
 * Starts (or replaces) the singleton Wayland ScreenCast session and returns its metadata.
 */
async function startSession(options) {
  const myGeneration = ++sessionGeneration;
  return enqueueSessionTransition(async () => {
    if (activeSession) {
      const prev = activeSession;
      activeSession = null;
      await closeActiveSession(prev).catch(() => {});
    } else if (activeClosePromise) {
      await activeClosePromise.catch(() => {});
    }

    if (myGeneration !== sessionGeneration) {
      throw new Error('[SESSION_CLOSED] Session start cancelled or superseded');
    }

    const session = await createScreencastSession(options);

    if (myGeneration !== sessionGeneration) {
      await session.close().catch(() => {});
      throw new Error('[SESSION_CLOSED] Session stopped while starting');
    }

    if (activeSession) {
      const prev = activeSession;
      activeSession = null;
      await closeActiveSession(prev).catch(() => {});
    }

    activeSession = session;
    return {
      streams: session.streams,
      restoreToken: session.restoreToken,
    };
  });
}

/**
 * Captures one in-memory PNG-encoded frame per authorized monitor from the active singleton session.
 */
async function captureMonitors() {
  if (!activeSession) {
    throw new Error('[SESSION_CLOSED] No active screencast session');
  }
  return activeSession.captureMonitors();
}

/**
 * Returns the status of the active singleton ScreenCast session, or an inactive status object.
 */
async function getSessionStatus() {
  if (!activeSession) {
    return {
      active: false,
      portalClosed: false,
      closedReason: undefined,
      restoreToken: undefined,
      streams: [],
    };
  }
  return activeSession.getStatus();
}

/**
 * Stops the active singleton ScreenCast session and releases all PipeWire and portal resources.
 */
async function stopSession() {
  sessionGeneration += 1;
  const current = activeSession;
  activeSession = null;
  if (current) {
    await closeActiveSession(current);
  } else if (activeClosePromise) {
    await activeClosePromise;
  }
}

module.exports = {
  connectStreams,
  PipeWireCapture,
  ScreencastSession,
  createScreencastSession,
  startSession,
  captureMonitors,
  getSessionStatus,
  stopSession,
};

