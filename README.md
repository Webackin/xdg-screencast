# xdg-screencast

Rust + Node.js (`napi-rs`) monorepo for Linux Wayland screen capture via **XDG Desktop Portal** (`org.freedesktop.portal.ScreenCast`) and **PipeWire**, with zero Python or GStreamer dependencies.

## Packages

| Package | Role | Docs |
| --- | --- | --- |
| `xdg-screencast` | XDG Desktop Portal D-Bus negotiation (`openSession`, `PortalSession`, `restoreToken`, `Closed` signal) | [packages/xdg-screencast/README.md](./packages/xdg-screencast/README.md) |
| `xdg-screencast-frames` | PipeWire multi-monitor frame capture, on-demand PNG encoding, and high-level session API | [packages/xdg-screencast-frames/README.md](./packages/xdg-screencast-frames/README.md) |

## Quick Start

```bash
npm install xdg-screencast-frames
```

```ts
import { startSession, captureMonitors, stopSession } from 'xdg-screencast-frames';

const session = await startSession({ multiple: true, cursorMode: 'embedded' });
console.log('Authorized monitors:', session.streams);

const frames = await captureMonitors();
for (const frame of frames) {
  console.log(`Monitor ${frame.nodeId}: ${frame.width}x${frame.height} (${frame.png.length} B)`);
}

await stopSession();
```

For `createScreencastSession()`, low-level split usage (`openSession` + `connectStreams`), full TypeScript types, and error codes, see [xdg-screencast](./packages/xdg-screencast/README.md) and [xdg-screencast-frames](./packages/xdg-screencast-frames/README.md).

## Wayland Guarantees

- **Multi-monitor & cursor**: Requests `multiple: true` and `CursorMode::EMBEDDED` by default.
- **Persistent authorization**: Uses `PersistMode::ExplicitlyRevoked` and returns `restoreToken`.
- **Damage-driven GNOME support**: Keeps the latest valid `RawFrame` in RAM per active `Streaming` monitor so static screens do not time out or turn black.
- **Fail-closed revocation**: Listens to D-Bus `Session.Closed` and refuses stale frames when paused, errored, or closed.

## Linux Prerequisites & Development

- **Runtime**: `libpipewire-0.3-0` and `xdg-desktop-portal` with your compositor backend (`-gnome`, `-kde`, `-wlr`, `-hyprland`).
- **Build from source** (Debian/Ubuntu): `sudo apt-get install -y libpipewire-0.3-dev libclang-dev pkg-config`

```bash
npm install
cargo test --workspace
npm run build
```

## License

MIT — see [LICENSE](./LICENSE).
