# xdg-screencast

Rust + Node.js (`napi-rs`) monorepo for capturing Linux Wayland monitors via **XDG Desktop Portal** (`org.freedesktop.portal.ScreenCast`) and **PipeWire** (`libpipewire-0.3`), with zero Python or GStreamer dependencies.

## Monorepo Architecture

The repository is organized as a Cargo + npm workspaces monorepo with two publishable npm packages:

| Package | Path | Responsibility |
| --- | --- | --- |
| [`xdg-screencast`](./packages/xdg-screencast) | `packages/xdg-screencast` | XDG Desktop Portal ScreenCast negotiation over D-Bus (`ashpd`): `CreateSession`, `SelectSources` (`multiple: true`, embedded cursor by default, `PersistMode::ExplicitlyRevoked` + `restoreToken`), `Start`, `OpenPipeWireRemote` (PipeWire remote `fd`), stream metadata, and live `Session.Closed` signal monitoring. |
| [`xdg-screencast-frames`](./packages/xdg-screencast-frames) | `packages/xdg-screencast-frames` | Dedicated PipeWire capture thread (`pipewire-rs` + `libspa`), CPU-mappable buffer negotiation (`MemPtr` / `MemFd`, `MAP_BUFFERS`), SPA stride handling, damage-driven RAM caching of the latest `RawFrame` per monitor, on-demand in-memory PNG encoding (`png`), plus a high-level orchestration API combining `xdg-screencast` and `xdg-screencast-frames`. |

### Preserved Wayland Guarantees

- **Multi-monitor & cursor embedded**: Requests `multiple: true` and `CursorMode::EMBEDDED` by default (configurable to `'hidden'` or `'metadata'`).
- **Restore token support**: Uses `PersistMode::ExplicitlyRevoked` and exposes `restoreToken` for persistent authorization across app restarts.
- **Immediate revocation detection**: Subscribes to the D-Bus `org.freedesktop.portal.Session.Closed` signal and fails closed when revoked or stopped.
- **Damage-driven GNOME Wayland support**: Keeps one persistent PipeWire stream per monitor `nodeId` on a dedicated worker thread and retains the last valid `RawFrame` in RAM for active `Streaming` monitors whose pixels have not changed, preventing black frames or timeouts on static displays while never serving cached frames from paused, errored, or closed streams.
- **Correct SPA buffer & stride handling**: Extracts CPU-readable `BGRx`, `BGRA`, `RGBx`, and `RGBA` buffers using `chunk.stride()`, `chunk.offset()`, and `chunk.size()`, skipping `CORRUPTED` chunks.
- **Normalized error codes**: Rejected promises include structured prefixes:
  - `[PERMISSION_DENIED]`: User cancelled or denied the ScreenCast portal prompt, or no streams were granted.
  - `[PORTAL_ERROR]`: D-Bus or `org.freedesktop.portal.ScreenCast` error/unavailability, or invalid portal options.
  - `[SESSION_CLOSED]`: Session closed or revoked via D-Bus `Closed`, explicit `close()`/`stopSession()`, or no active session.
  - `[STREAM_TIMEOUT]`: One or more authorized monitor streams failed to deliver a valid active frame within the timeout.
  - `[STREAM_ERROR]`: PipeWire FD duplication, stream creation, format negotiation, or buffer mapping error.
  - `[ENCODING_ERROR]`: Frame validation or in-memory PNG encoding error.

## Linux System Prerequisites

### Runtime
- `libpipewire-0.3-0` (PipeWire runtime)
- `xdg-desktop-portal` with your compositor's ScreenCast backend (e.g. `xdg-desktop-portal-gnome`, `xdg-desktop-portal-kde`, `xdg-desktop-portal-wlr`, or `xdg-desktop-portal-hyprland`)

### Building from Source
On Debian / Ubuntu:
```bash
sudo apt-get update
sudo apt-get install -y libpipewire-0.3-dev libclang-dev pkg-config
```

On Fedora:
```bash
sudo dnf install -y pipewire-devel clang-devel pkgconf-pkg-config
```

On Arch Linux:
```bash
sudo pacman -S pipewire clang pkgconf
```

Verify `libpipewire-0.3` is discoverable:
```bash
pkg-config --modversion libpipewire-0.3
```

## TypeScript Usage Examples

### 1. High-Level API (`xdg-screencast-frames`)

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
  });

  console.log('Authorized monitors:', session.streams);
  console.log('Restore token:', session.restoreToken);

  const frames = await captureMonitors();
  for (const frame of frames) {
    console.log(
      `Monitor ${frame.nodeId}: ${frame.width}x${frame.height}, PNG ${frame.png.length} bytes`
    );
  }

  const status = await getSessionStatus();
  console.log('Session active:', status.active, status.streams);

  await stopSession();
}

main().catch(console.error);
```

You can also manage explicit session instances with `createScreencastSession(options)`:

```ts
import { createScreencastSession } from 'xdg-screencast-frames';

const session = await createScreencastSession({
  multiple: true,
  captureTimeoutMs: 5000,
});

try {
  const frames = await session.captureMonitors();
  console.log(`Captured ${frames.length} monitor(s)`);
} finally {
  await session.close();
}
```

### 2. Low-Level Split Two-Package API (`xdg-screencast` + `xdg-screencast-frames`)

Use the two packages directly when you want to separate D-Bus portal negotiation from PipeWire frame capture:

```ts
import { openSession } from 'xdg-screencast';
import { connectStreams } from 'xdg-screencast-frames';

async function captureWithSplitPackages() {
  const portal = await openSession({
    multiple: true,
    cursorMode: 'embedded',
  });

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
  } finally {
    await capture.close();
    await portal.close();
  }
}

captureWithSplitPackages().catch(console.error);
```

## Development & Local Build

```bash
npm install
cargo test --workspace
npm run build
```

Or build each package individually:

```bash
npm run build --workspace=xdg-screencast
npm run build --workspace=xdg-screencast-frames
```

## License

MIT — see [LICENSE](./LICENSE).

