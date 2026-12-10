# xdg-screencast-frames

Native Node.js addon written in Rust (`napi-rs`) for multi-monitor **PipeWire** video capture (`pipewire-rs` + `libspa`) and on-demand in-memory PNG encoding (`png`), bundled with a high-level orchestration API built on top of [`xdg-screencast`](../xdg-screencast/README.md).

## Installation

```bash
npm install xdg-screencast-frames
```

### Linux Prerequisites

- **Runtime**: `libpipewire-0.3-0` and `xdg-desktop-portal` with your compositor backend (`-gnome`, `-kde`, `-wlr`, `-hyprland`).
- **Building from source** (Debian/Ubuntu): `sudo apt-get install -y libpipewire-0.3-dev libclang-dev pkg-config`

## High-Level API

### Singleton Session (`startSession` / `captureMonitors` / `stopSession`)

```ts
import {
  startSession,
  captureMonitors,
  getSessionStatus,
  stopSession,
} from 'xdg-screencast-frames';

async function main() {
  const session = await startSession({
    multiple: true,
    cursorMode: 'embedded',
    restoreToken: process.env.RESTORE_TOKEN,
    captureTimeoutMs: 5000,
  });

  console.log('Monitors:', session.streams);
  console.log('Restore token:', session.restoreToken);

  const frames = await captureMonitors();
  for (const frame of frames) {
    console.log(
      `Monitor ${frame.nodeId}: ${frame.width}x${frame.height}, PNG ${frame.png.length} bytes`
    );
  }

  const status = await getSessionStatus();
  console.log('Active:', status.active, 'Streams:', status.streams);

  await stopSession();
}

main().catch(console.error);
```

### Instance Session (`createScreencastSession` / `ScreencastSession`)

```ts
import { createScreencastSession } from 'xdg-screencast-frames';

const session = await createScreencastSession({
  multiple: true,
  cursorMode: 'embedded',
  captureTimeoutMs: 5000,
});

try {
  const frames = await session.captureMonitors();
  console.log(`Captured ${frames.length} monitor(s)`);
} finally {
  await session.close();
}
```

#### High-Level Types

- `ScreencastSessionOptions`: `OpenSessionOptions & { captureTimeoutMs?: number }`
- `SessionInfo`: `{ streams: Array<StreamMetadata>; restoreToken?: string | null }`
- `SessionStatus`: `{ active: boolean; portalClosed: boolean; closedReason?: string | null; restoreToken?: string | null; streams: Array<StreamStatus> }`
- `ScreencastSession`:
  - Getters: `fd: number`, `streams: Array<StreamMetadata>`, `restoreToken: string | null`, `isClosed: boolean`, `closedReason: string | null`
  - Methods: `captureMonitors(): Promise<Array<MonitorFrame>>`, `getStatus(): Promise<SessionStatus>`, `close(): Promise<void>`

## Low-Level Split API (`openSession` + `connectStreams`)

Use `connectStreams` directly when managing the D-Bus portal session via `xdg-screencast` yourself:

```ts
import { openSession } from 'xdg-screencast';
import { connectStreams } from 'xdg-screencast-frames';

const portal = await openSession({ multiple: true, cursorMode: 'embedded' });
const capture = connectStreams(portal.fd, portal.streams, {
  captureTimeoutMs: 5000,
});

try {
  if (portal.isClosed) {
    capture.notifyPortalClosed(portal.closedReason);
    throw new Error(`[SESSION_CLOSED] ${portal.closedReason ?? 'Portal closed'}`);
  }

  const frames = await capture.captureMonitors();
  for (const frame of frames) {
    console.log(`nodeId=${frame.nodeId} ${frame.width}x${frame.height} bytes=${frame.png.length}`);
  }

  const streamStatuses = await capture.getStreamsStatus();
  console.log('Stream statuses:', streamStatuses);
} finally {
  await capture.close();
  await portal.close();
}
```

### `PipeWireCapture` & `connectStreams`

- `connectStreams(fd: number, streams: Array<StreamDescriptor>, options?: ConnectOptions | null): PipeWireCapture`: Duplicates `fd` safely (`F_DUPFD_CLOEXEC`) and spawns a dedicated PipeWire thread connecting one persistent stream per `nodeId`.
- `PipeWireCapture.captureMonitors(): Promise<Array<MonitorFrame>>`
- `PipeWireCapture.getStreamsStatus(): Promise<Array<StreamStatus>>`
- `PipeWireCapture.notifyPortalClosed(reason?: string | null): void`
- `PipeWireCapture.isClosed` (`boolean` getter)
- `PipeWireCapture.close(): Promise<void>`

## Capture Behavior

- **Damage-driven GNOME Wayland support**: Keeps the last valid `RawFrame` in RAM per active `Streaming` monitor so idle secondary screens without pixel damage do not cause timeouts or black frames.
- **CPU-readable SPA negotiation**: Negotiates `BGRx`, `BGRA`, `RGBx`, and `RGBA` over `MemPtr`/`MemFd` (`MAP_BUFFERS`) and respects SPA `chunk.stride()`, `offset`, and `size`.
- **Fail-closed**: Discards cached frames and rejects immediately if a stream becomes `paused`, `error`, or `closed`, or if the portal session is closed.

## Error Codes

Rejected promises and thrown errors include a structured prefix in `error.message`:

- `[SESSION_CLOSED]`: Capture or portal session closed/revoked, or no active session exists.
- `[STREAM_TIMEOUT]`: One or more authorized monitor streams failed to deliver an active valid frame before `captureTimeoutMs`.
- `[STREAM_ERROR]`: Invalid PipeWire FD, stream creation/negotiation failure, or stream error state.
- `[ENCODING_ERROR]`: Frame validation or in-memory PNG encoding error.

*(When using the high-level API, `[PERMISSION_DENIED]` and `[PORTAL_ERROR]` from [`xdg-screencast`](../xdg-screencast/README.md#error-codes) may also be thrown.)*

## License

MIT — see [LICENSE](./LICENSE) (or the [monorepo README](../../README.md)).
