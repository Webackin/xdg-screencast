# xdg-screencast

Native Node.js addon written in Rust (`napi-rs`) for negotiating Linux Wayland screen cast sessions via **XDG Desktop Portal** (`org.freedesktop.portal.ScreenCast`) over D-Bus (`ashpd`).

This package handles portal authorization, multi-monitor selection, embedded cursor mode, `restoreToken` persistence, PipeWire remote file descriptor retrieval (`fd`), and live D-Bus `Session.Closed` monitoring — with zero PipeWire or image-encoding dependencies. To capture frames from the PipeWire `fd`, pair it with [`xdg-screencast-frames`](../xdg-screencast-frames/README.md).

## Installation

```bash
npm install xdg-screencast
```

### Linux Runtime Prerequisites

- `xdg-desktop-portal` and a compositor ScreenCast backend (e.g. `xdg-desktop-portal-gnome`, `xdg-desktop-portal-kde`, `xdg-desktop-portal-wlr`, or `xdg-desktop-portal-hyprland`).

## Usage

```ts
import { openSession, type OpenSessionOptions } from 'xdg-screencast';

const options: OpenSessionOptions = {
  multiple: true,
  cursorMode: 'embedded',
  restoreToken: process.env.RESTORE_TOKEN,
};

const session = await openSession(options);

try {
  console.log('PipeWire FD:', session.fd);
  console.log('Restore token:', session.restoreToken);
  console.log('Streams:', session.streams);

  const status = session.getStatus();
  console.log('Session active:', status.active);
} finally {
  await session.close();
}
```

## API Reference

### `openSession(options?: OpenSessionOptions | null): Promise<PortalSession>`

Opens a ScreenCast session (`CreateSession` -> `SelectSources` -> `Start` -> `OpenPipeWireRemote`) with `PersistMode::ExplicitlyRevoked` and subscribes to D-Bus `Session.Closed` before source selection.

#### `OpenSessionOptions`

| Property | Type | Default | Description |
| --- | --- | --- | --- |
| `restoreToken` | `string` | `undefined` | Optional restore token from a previous session. |
| `multiple` | `boolean` | `true` | Allow selecting multiple monitors in the portal dialog. |
| `cursorMode` | `string` | `'embedded'` | Cursor mode: `'embedded'`, `'hidden'`, or `'metadata'`. |

### `PortalSession`

| Member | Type | Description |
| --- | --- | --- |
| `fd` | `number` (getter) | PipeWire remote file descriptor from `OpenPipeWireRemote`, or `-1` once closed. |
| `streams` | `Array<StreamMetadata>` (getter) | Authorized PipeWire streams returned by the portal. |
| `restoreToken` | `string \| null` (getter) | Portal restore token (`PersistMode::ExplicitlyRevoked`), if any. |
| `isClosed` | `boolean` (getter) | Whether the session has been closed/revoked via D-Bus `Closed` or `close()`. |
| `closedReason` | `string \| null` (getter) | Recorded closure/revocation reason from the D-Bus `Closed` signal, if any. |
| `getStatus()` | `PortalSessionStatus` | Synchronous snapshot of `{ active, portalClosed, closedReason, restoreToken, fd, streams }`. |
| `close()` | `Promise<void>` | Closes the D-Bus session, stops the `Closed` signal listener, and releases the PipeWire FD (idempotent). |

#### `StreamMetadata`

```ts
export interface StreamMetadata {
  nodeId: number;
  x?: number;
  y?: number;
  width?: number;
  height?: number;
  sourceType: string;
  id?: string;
  pipewireSerial?: number;
}
```

#### `PortalSessionStatus`

```ts
export interface PortalSessionStatus {
  active: boolean;
  portalClosed: boolean;
  closedReason?: string;
  restoreToken?: string;
  fd?: number;
  streams: Array<StreamMetadata>;
}
```

## Error Codes

Rejected promises include a machine-readable prefix in `error.message`:

- `[PERMISSION_DENIED]`: User cancelled or denied the ScreenCast portal dialog, or no monitor streams were granted.
- `[PORTAL_ERROR]`: D-Bus or `org.freedesktop.portal.ScreenCast` error/unavailability, or invalid `cursorMode`.
- `[SESSION_CLOSED]`: The portal session has been closed or revoked.

## License

MIT — see [LICENSE](./LICENSE) (or the [monorepo README](../../README.md)).
