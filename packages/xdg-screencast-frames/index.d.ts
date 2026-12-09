import type { OpenSessionOptions, StreamMetadata } from 'xdg-screencast';
import {
  type ConnectOptions,
  type MonitorFrame,
  PipeWireCapture,
  type StreamDescriptor,
  type StreamStatus,
  connectStreams,
} from './binding';

export type {
  ConnectOptions,
  MonitorFrame,
  OpenSessionOptions,
  StreamDescriptor,
  StreamMetadata,
  StreamStatus,
};
export { PipeWireCapture, connectStreams };

export interface ScreencastSessionOptions extends OpenSessionOptions {
  /** Capture timeout in milliseconds while waiting for initial/active frames (defaults to 5000). */
  captureTimeoutMs?: number;
}

export interface SessionInfo {
  streams: Array<StreamMetadata>;
  restoreToken?: string | null;
}

export interface SessionStatus {
  active: boolean;
  portalClosed: boolean;
  closedReason?: string | null;
  restoreToken?: string | null;
  streams: Array<StreamStatus>;
}

export declare class ScreencastSession {
  readonly fd: number;
  readonly streams: Array<StreamMetadata>;
  readonly restoreToken: string | null;
  readonly isClosed: boolean;
  readonly closedReason: string | null;

  captureMonitors(): Promise<Array<MonitorFrame>>;
  getStatus(): Promise<SessionStatus>;
  close(): Promise<void>;
}

/** Opens an XDG Desktop Portal ScreenCast session and connects persistent PipeWire streams. */
export declare function createScreencastSession(
  options?: ScreencastSessionOptions | null
): Promise<ScreencastSession>;

/** Starts (or replaces) the singleton Wayland ScreenCast session and returns its metadata. */
export declare function startSession(
  options?: ScreencastSessionOptions | null
): Promise<SessionInfo>;

/** Captures one in-memory PNG-encoded frame per authorized monitor from the active singleton session. */
export declare function captureMonitors(): Promise<Array<MonitorFrame>>;

/** Returns the status of the active singleton ScreenCast session, or an inactive status object. */
export declare function getSessionStatus(): Promise<SessionStatus>;

/** Stops the active singleton ScreenCast session and releases all PipeWire and portal resources. */
export declare function stopSession(): Promise<void>;

