# Minimoon Sync Server

Standalone LAN and USB file sharing server for Minimoon Sync.

## CLI

Install from crates.io:

```sh
cargo install minimoon-sync-server
```

Run the server:

```sh
minimoon-sync-server /path/to/music
```

Run directly from a source checkout:

```sh
cargo run -- /path/to/music
```

The command starts the sharing server, prints a summary table with the number and total size of syncable files, hostname, LAN IP address, and the URL to enter in the iPhone app, then keeps running until Ctrl-C.

The default listening port is `41324`.
The server listens on all IPv4 interfaces, advertises `_minimoonsync._tcp` over Bonjour / mDNS (with `id`, `name`, and `pv=1` TXT records) while running, and shows the preferred private LAN address for manual fallback in the iPhone app. The Bonjour advertisement is withdrawn cleanly on shutdown.

Optional flags:

- `--verbose` or `-v` enables request and path-resolution debug logging.
- `--usb` also serves the iPhone app over the USB cable (see [USB Transport](#usb-transport)) and prints USB connection changes. When LAN sharing is available, both transports run together. If no private LAN address is available or the LAN port is busy, USB starts on its own. Restart the server to enable LAN sharing once it becomes available. Not available on Windows yet.
- `--allow-top-level-directory-symlinks` lets top-level directory symlinks inside the shared directory point to syncable files outside the shared directory. This is off by default.

## HTTP API

- `GET /files` returns syncable files as JSON:

```json
[
  {
    "path": "Album/track.mp3",
    "size": 1234,
    "last_modified": 1710000000000
  }
]
```

- `GET /file-by-path?path=Album%2Ftrack.mp3` downloads a syncable file by relative path.
- `GET /file/...` serves files from the shared directory. This legacy endpoint is deprecated and will be removed in a future update. Use `/file-by-path?path=...` for all new clients.

If the shared directory disappears or the scan reports an error, `GET /files` returns HTTP 503. Clients should retry before planning any deletions.

When embedding the server, pass relative file or directory paths to `with_selected_roots`. The selection applies to listings and downloads, including the legacy route. Selecting `Album` includes `Album/track.mp3` and excludes `Album Live/track.mp3`. An empty selection shares the whole directory.

## Syncable Files

The server includes these extensions:

- `jpg`
- `jpeg`
- `png`
- `webp`
- `m4a`
- `mp3`
- `wav`
- `ogg`
- `opus`
- `flac`
- `lrc`

It excludes hidden files/directories and common Windows metadata files:

- `desktop.ini`
- `AlbumArtSmall*`
- `AlbumArt_{*}*`

`/file-by-path` only accepts relative child paths inside the shared directory and rejects traversal, hidden paths, and non-syncable files. By default, symlinks that resolve outside the shared directory are rejected. When the CLI is started with `--allow-top-level-directory-symlinks`, files under a top-level directory symlink are included in `/files` and can be downloaded through `/file-by-path`; direct file symlinks that point outside the shared directory remain rejected.

## USB Transport

Wi-Fi is slow for large libraries, so the same HTTP API can also be carried over the USB cable. USB is supported on macOS (and Linux); Windows is HTTP-only for now. It is an additional transport: the LAN listener on `41324` is unchanged, and both transports share the current sync routes, so `/files` filtering and `/file-by-path` validation are identical.

Through usbmuxd only the computer can open a connection, and only to a TCP port the iPhone app is listening on. So the direction is reversed: the desktop connects to the phone, and then serves HTTP to it over that connection.

The deprecated LAN-only `/file/<path>` route is unavailable over USB.

### Contract with the iOS app

Each USB server run generates a UUID and includes it in the `X-MiniMoon-USB-Session` response header. `GET /usb-session` returns 204 with that header. The app checks it before applying a plan and validates the listing and each download against it. After restarting the server or switching computers, prepare again. The identifier prevents accidentally mixing shares and does not authenticate a peer.

- While sync is active, the iOS app listens on device port **`41325`** (`USB_DEVICE_PORT`). It stops listening when sync ends.
- The desktop watches usbmuxd for iPhones attached over USB (network-attached devices are ignored). For each one it keeps a pool of `pool_size` tunnels (default **8**, `DEFAULT_USB_POOL_SIZE`) open to port `41325`.
- Each accepted tunnel is one plain HTTP/1.1 connection. **The phone is the HTTP client and the desktop is the server.** The desktop sends nothing until the phone sends a request. Keep-alive works: the phone may send any number of requests on a tunnel, one at a time.
- When a tunnel closes, from either side, the desktop opens a new one. While the port is refused (the app is not listening), the desktop retries with a quiet backoff from 250 ms up to 2 s per tunnel. A tunnel that the phone closes before sending any request also counts as a failure, so accepting and immediately closing does not cause a busy loop.
- Idle tunnels are never timed out by the desktop. The phone may close idle tunnels at any time; the pool refills.
- In the app, a small forwarder listens on `127.0.0.1`. Each local TCP connection from `HTTPClient` is paired with one idle tunnel, and bytes are copied both ways until either side closes; then both are closed. If no tunnel is idle, the forwarder waits for the next one to be accepted. `SyncService` only changes the host it points at, for example `http://127.0.0.1:<forwarder port>/files`.
- **The pool must be at least as large as the app's download concurrency.** `SyncService.maximumConcurrentDownloads` is currently 4 and `HTTPClient` allows 4 connections per host, so the default of 8 leaves room for the listing request and for tunnels being reopened. If the app's concurrency rises above 8, raise `pool_size` to match.
- There is no authentication on either transport; the USB tunnel can only be opened by the computer the phone is plugged into and has trusted.

### usbmuxd

- macOS (and Linux): Unix socket `/var/run/usbmuxd`.
- Windows: not supported yet, because it has not been tested there. `USB_SUPPORTED` is `false` and `run_usb_transport` reports `Unsupported` and returns. Enabling it later means connecting to TCP `127.0.0.1:27015`, provided by Apple Mobile Device Service (installed with the Apple Devices app or iTunes), and telling the user to install that when the connection is refused.
- `USBMUXD_SOCKET_ADDRESS` overrides the address, as `UNIX:/path` or `host:port`, the same as libimobiledevice.

The client speaks the plist protocol (version 1, message type 8, 16-byte little-endian header) and uses only `Listen` and `Connect`. `PortNumber` is sent in network byte order. It is a small hand-written client (`src/usb/usbmux.rs`) on top of the `plist` crate rather than a dependency on `idevice`. `idevice` is MIT-licensed and actively released, but it is a whole-device toolkit on a fast-moving `0.1.x` line, and even with only its `usbmuxd` feature it adds about 20 crates beyond what this feature needs (the `futures` family, `rand`, `chacha20`, `thiserror`, `syn` 3, a second `base64`), while this crate uses two messages. The `usb` feature adds `plist` (MIT) and its 10 dependencies; `hyper`, `hyper-util`, and `tower-service` were already in the tree through `axum`.

## Library Usage

```toml
[dependencies]
minimoon-sync-server = "0.5"
```

The library exports `ServerConfig`, `run_server`, `iter_files`, `preferred_bind_ip`, and the `FileInfo` JSON shape used by Minimoon Sync. `iter_files` reads entries as they are requested instead of allocating the full list first. To allow top-level directory symlinks, use `ServerConfig::with_allow_top_level_directory_symlinks(true)` or pass `FileAccessOptions` to the option-aware path helpers.

### USB

The USB transport is in the default `usb` feature. Nothing runs unless you call `run_usb_transport`; build with `default-features = false` to leave out its code and the `plist` dependency.

```rust
use minimoon_sync_server::{run_usb_transport, ServerConfig, UsbOptions, UsbStatus};
use tokio::sync::{oneshot, watch};

let config = ServerConfig::new(path).with_selected_roots(selected_roots);
let (status_tx, mut status_rx) = watch::channel(UsbStatus::default());
let (usb_shutdown_tx, usb_shutdown_rx) = oneshot::channel();
let usb_task = tokio::spawn(run_usb_transport(
    config,
    UsbOptions::default(),
    usb_shutdown_rx,
    Some(status_tx),
));

// Observe status independently so the caller can stop sharing.
let monitor = tokio::spawn(async move {
    while status_rx.changed().await.is_ok() {
        println!("{}", status_rx.borrow_and_update().summary());
    }
});

tokio::signal::ctrl_c().await?;
let _ = usb_shutdown_tx.send(true);
usb_task.await??;
monitor.await?;
```

`run_usb_transport` runs alongside `run_server` with its own shutdown channel. It does not need a LAN address, so USB sync also works when the computer is offline. It returns after shutdown and publishes a final `Stopped` status.

`UsbStatus` has:

- `service`: `Starting`, `Available`, `Unavailable { reason }` (user-facing text), `Stopped`, or `Unsupported` (Windows).
- `devices`: one `UsbDeviceStatus` per iPhone attached over USB, with `serial_number` (UDID), `device_id`, `open_connections`, and `pool_size`.
- `is_connected()`: some device has an open tunnel, so the app is listening.
- `summary()`: one line for the UI, one of "iPhone connected over USB", "iPhone attached over USB. Open MiniMoon to sync over the cable.", "No iPhone connected over USB", the unavailable reason, "Starting USB sync", "USB sync is off", or "USB sync is not available on this computer yet. Sync over Wi-Fi.".

Check `USB_SUPPORTED` to hide USB controls on platforms without it (Windows). Calling `run_usb_transport` there is safe: it publishes `Unsupported` and returns, so the app does not need its own `cfg` gates.

`UsbOptions` sets `pool_size`, `device_port`, `usbmuxd_addr`, and the backoff timings.

For unreleased changes, depend on Git directly:

```toml
[dependencies]
minimoon-sync-server = { git = "https://github.com/milesegan/minimoon-sync-server.git" }
```
