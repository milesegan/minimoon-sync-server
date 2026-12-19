//! USB transport: serves the same HTTP API to an iPhone over the USB cable.
//!
//! usbmuxd only lets the computer open connections, and only to a port the
//! phone is listening on. So while sync is active the iOS app listens on
//! [`USB_DEVICE_PORT`], and this module keeps a pool of usbmux tunnels open to
//! that port on every attached iPhone. Each tunnel is an ordinary HTTP/1.1
//! connection with the phone as the client, served by the same sync handlers as
//! the LAN listener. See the README for the full contract with the iOS app.

mod usbmux;

pub use usbmux::{UsbmuxdAddr, USBMUXD_SOCKET_ADDRESS_ENV};

use crate::server::{sync_router, with_http_layers, ServerConfig};
use anyhow::Result;
use axum::http::{HeaderValue, StatusCode};
use axum::{middleware, response::Response, routing::get, Router};
use hyper::body::Incoming;
use hyper_util::rt::TokioIo;
use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::oneshot::Receiver;
use tokio::sync::watch;
use tokio::task::JoinSet;
use tower_service::Service;
use tracing::debug;
use usbmux::{ConnectError, ListenEvent, MuxStream};

/// Whether this platform runs the USB transport. Windows is HTTP-only for now:
/// Apple Mobile Device Service support has not been tested there, so
/// [`run_usb_transport`] reports [`UsbServiceState::Unsupported`] and returns.
pub const USB_SUPPORTED: bool = cfg!(not(windows));

/// Port the iOS app listens on, on the device, while sync is active.
pub const USB_DEVICE_PORT: u16 = 41325;

/// Tunnels kept open per device. The iOS app downloads up to four files at once
/// (`SyncService.maximumConcurrentDownloads`); the extra tunnels cover the
/// listing request and connections that are being reopened.
pub const DEFAULT_USB_POOL_SIZE: usize = 8;

/// Settings for [`run_usb_transport`].
#[derive(Clone, Debug)]
pub struct UsbOptions {
    /// Port on the device to open tunnels to.
    pub device_port: u16,
    /// Tunnels kept open per device. Must be at least the app's download concurrency.
    pub pool_size: usize,
    pub usbmuxd_addr: UsbmuxdAddr,
    /// First delay after a tunnel fails to open; it doubles up to `max_backoff`.
    pub min_backoff: Duration,
    pub max_backoff: Duration,
    /// Delay before reconnecting to usbmuxd after it is unavailable or goes away.
    pub usbmuxd_retry_interval: Duration,
}

impl Default for UsbOptions {
    fn default() -> Self {
        Self {
            device_port: USB_DEVICE_PORT,
            pool_size: DEFAULT_USB_POOL_SIZE,
            usbmuxd_addr: UsbmuxdAddr::platform_default(),
            min_backoff: Duration::from_millis(250),
            max_backoff: Duration::from_secs(2),
            usbmuxd_retry_interval: Duration::from_secs(3),
        }
    }
}

impl UsbOptions {
    pub fn with_pool_size(mut self, pool_size: usize) -> Self {
        self.pool_size = pool_size;
        self
    }

    pub fn with_device_port(mut self, device_port: u16) -> Self {
        self.device_port = device_port;
        self
    }

    /// A pool always has at least one tunnel.
    fn effective_pool_size(&self) -> usize {
        self.pool_size.max(1)
    }

    pub fn with_usbmuxd_addr(mut self, usbmuxd_addr: UsbmuxdAddr) -> Self {
        self.usbmuxd_addr = usbmuxd_addr;
        self
    }
}

/// Whether the computer's usbmuxd service can be reached.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum UsbServiceState {
    #[default]
    Starting,
    /// Connected to usbmuxd and watching for devices.
    Available,
    /// usbmuxd could not be reached; retried periodically. `reason` is user-facing.
    Unavailable { reason: String },
    /// [`run_usb_transport`] has shut down.
    Stopped,
    /// USB sync is not available on this platform (see [`USB_SUPPORTED`]).
    Unsupported,
}

/// An iPhone attached over USB.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UsbDeviceStatus {
    /// usbmuxd's ID for this attachment. It changes each time the device is plugged in.
    pub device_id: u64,
    /// The device UDID.
    pub serial_number: String,
    /// Tunnels currently open to the app. Zero means the app is not listening.
    pub open_connections: usize,
    pub pool_size: usize,
}

impl UsbDeviceStatus {
    /// True when the app is listening and at least one tunnel is open.
    pub fn is_app_connected(&self) -> bool {
        self.open_connections > 0
    }
}

/// Snapshot of the USB transport, published through a `watch` channel.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct UsbStatus {
    pub service: UsbServiceState,
    /// iPhones attached over USB (network-attached devices are ignored).
    pub devices: Vec<UsbDeviceStatus>,
}

impl UsbStatus {
    /// True when at least one device has an open tunnel to the app.
    pub fn is_connected(&self) -> bool {
        self.devices.iter().any(UsbDeviceStatus::is_app_connected)
    }

    /// One-line, user-facing description, e.g. "iPhone connected over USB".
    pub fn summary(&self) -> String {
        match &self.service {
            UsbServiceState::Starting => "Starting USB sync".to_string(),
            UsbServiceState::Stopped => "USB sync is off".to_string(),
            UsbServiceState::Unsupported => {
                "USB sync is not available on this computer yet. Sync over Wi-Fi.".to_string()
            }
            UsbServiceState::Unavailable { reason } => reason.clone(),
            UsbServiceState::Available if self.is_connected() => {
                "iPhone connected over USB".to_string()
            }
            UsbServiceState::Available if !self.devices.is_empty() => {
                "iPhone attached over USB. Open MiniMoon to sync over the cable.".to_string()
            }
            UsbServiceState::Available => "No iPhone connected over USB".to_string(),
        }
    }
}

/// Serves the sync API over USB to every attached iPhone until `shutdown` fires.
///
/// Runs independently of [`crate::run_server`]: the LAN listener is unaffected,
/// and USB keeps working without a LAN. Both use the same sync handlers, so file
/// filtering and path validation are identical. If `status` is given, it
/// receives every change to [`UsbStatus`].
pub async fn run_usb_transport(
    config: ServerConfig,
    options: UsbOptions,
    shutdown: Receiver<bool>,
    status: Option<watch::Sender<UsbStatus>>,
) -> Result<()> {
    let status = status.unwrap_or_else(|| watch::channel(UsbStatus::default()).0);
    if !USB_SUPPORTED {
        status.send_replace(UsbStatus {
            service: UsbServiceState::Unsupported,
            devices: Vec::new(),
        });
        return Ok(());
    }
    if config.root_dir.as_os_str().is_empty() {
        status.send_replace(UsbStatus {
            service: UsbServiceState::Stopped,
            devices: Vec::new(),
        });
        return Ok(());
    }

    // A new share (even on the same computer) must not inherit a previous plan.
    // This identifies a run, not a device, and is not an authentication credential.
    let session = HeaderValue::from_str(&uuid::Uuid::new_v4().to_string())?;
    let app = with_http_layers(sync_router(config))
        .route("/usb-session", get(|| async { StatusCode::NO_CONTENT }))
        .layer(middleware::map_response(move |mut response: Response| {
            response
                .headers_mut()
                .insert("x-minimoon-usb-session", session.clone());
            async move { response }
        }));
    let mut pools = HashMap::new();
    tokio::select! {
        _ = shutdown => {}
        _ = supervise(app, options, status.clone(), &mut pools) => {}
    }
    // Wait for every tunnel to close before a caller starts sharing a new folder.
    stop_pools(&mut pools).await;
    status.send_replace(UsbStatus {
        service: UsbServiceState::Stopped,
        devices: Vec::new(),
    });
    Ok(())
}

type DevicePools = HashMap<u64, JoinSet<()>>;

async fn stop_pools(pools: &mut DevicePools) {
    for pool in pools.values_mut() {
        pool.abort_all();
    }
    for pool in pools.values_mut() {
        pool.shutdown().await;
    }
    pools.clear();
}

/// Watches usbmuxd for devices and runs a tunnel pool for each USB attachment.
/// Never returns; it is cancelled by dropping it.
async fn supervise(
    app: Router,
    options: UsbOptions,
    status: watch::Sender<UsbStatus>,
    pools: &mut DevicePools,
) {
    let options = Arc::new(options);
    loop {
        let mut stream = match usbmux::listen(&options.usbmuxd_addr).await {
            Ok(stream) => stream,
            Err(error) => {
                let reason = match &error {
                    ConnectError::Usbmuxd(io_error) => {
                        options.usbmuxd_addr.unavailable_reason(io_error)
                    }
                    other => format!("The iPhone USB service (usbmuxd) is not usable: {other}"),
                };
                debug!("usbmuxd listen failed: {error}");
                set_unavailable(&status, reason);
                tokio::time::sleep(options.usbmuxd_retry_interval).await;
                continue;
            }
        };

        status.send_modify(|s| s.service = UsbServiceState::Available);
        loop {
            let message = match usbmux::read_message(&mut stream).await {
                Ok(message) => message,
                Err(error) => {
                    debug!("usbmuxd listen connection ended: {error:#}");
                    break;
                }
            };
            match usbmux::parse_listen_event(&message) {
                Ok(ListenEvent::Attached(device)) if device.is_usb() => {
                    if pools.contains_key(&device.device_id) {
                        continue;
                    }
                    debug!("iPhone attached over USB as device {}", device.device_id);
                    status.send_modify(|s| {
                        s.devices.push(UsbDeviceStatus {
                            device_id: device.device_id,
                            serial_number: device.serial_number.clone(),
                            open_connections: 0,
                            pool_size: options.effective_pool_size(),
                        })
                    });
                    pools.insert(
                        device.device_id,
                        spawn_pool(&app, &options, &status, device.device_id),
                    );
                }
                Ok(ListenEvent::Attached(device)) => {
                    debug!("ignoring {} attachment", device.connection_type);
                }
                Ok(ListenEvent::Detached { device_id }) => {
                    if let Some(pool) = pools.get_mut(&device_id) {
                        // Let the old connection guards drop before this ID can be reused.
                        pool.shutdown().await;
                        pools.remove(&device_id);
                        debug!("device {device_id} detached");
                        status.send_modify(|s| s.devices.retain(|d| d.device_id != device_id));
                    }
                }
                Ok(ListenEvent::Other(message_type)) => {
                    debug!("ignoring usbmuxd {message_type} message");
                }
                Err(error) => debug!("ignoring malformed usbmuxd message: {error:#}"),
            }
        }

        stop_pools(pools).await;
        set_unavailable(
            &status,
            "The iPhone USB service (usbmuxd) stopped. Reconnecting…".to_string(),
        );
        tokio::time::sleep(options.usbmuxd_retry_interval).await;
    }
}

fn set_unavailable(status: &watch::Sender<UsbStatus>, reason: String) {
    status.send_if_modified(|s| {
        let next = UsbServiceState::Unavailable { reason };
        let changed = s.service != next || !s.devices.is_empty();
        s.service = next;
        s.devices.clear();
        changed
    });
}

fn spawn_pool(
    app: &Router,
    options: &Arc<UsbOptions>,
    status: &watch::Sender<UsbStatus>,
    device_id: u64,
) -> JoinSet<()> {
    let mut pool = JoinSet::new();
    for _ in 0..options.effective_pool_size() {
        pool.spawn(run_tunnel_worker(
            app.clone(),
            options.clone(),
            status.clone(),
            device_id,
        ));
    }
    pool
}

/// Keeps one tunnel open to the device, reopening it whenever it closes.
async fn run_tunnel_worker(
    app: Router,
    options: Arc<UsbOptions>,
    status: watch::Sender<UsbStatus>,
    device_id: u64,
) {
    let mut backoff = Backoff::new(options.min_backoff, options.max_backoff);
    loop {
        match usbmux::connect_to_device(&options.usbmuxd_addr, device_id, options.device_port).await
        {
            Ok(stream) => {
                let requests = {
                    let _open = OpenConnection::new(&status, device_id);
                    serve_tunnel(app.clone(), stream).await
                };
                if requests > 0 {
                    backoff.reset();
                    continue;
                }
                // Closed without a request, e.g. the app stopped listening. Back
                // off so a phone that accepts and closes cannot cause a busy loop.
                debug!("tunnel to device {device_id} closed before any request");
            }
            // Refused is the normal state while the app is not listening, so stay quiet.
            Err(error) => debug!("tunnel to device {device_id} not opened: {error}"),
        }
        tokio::time::sleep(backoff.next_delay()).await;
    }
}

/// Serves HTTP/1.1 on one tunnel until the phone closes it. Returns the number
/// of requests served.
async fn serve_tunnel(app: Router, stream: MuxStream) -> usize {
    let served = Arc::new(AtomicUsize::new(0));
    let counter = served.clone();
    let service = hyper::service::service_fn(move |request: hyper::Request<Incoming>| {
        counter.fetch_add(1, Ordering::Relaxed);
        let mut app = app.clone();
        async move { app.call(request).await }
    });

    let mut builder = hyper::server::conn::http1::Builder::new();
    // Pool tunnels sit idle until the phone needs them, so never time out
    // waiting for a request.
    builder.header_read_timeout(None);
    if let Err(error) = builder
        .serve_connection(TokioIo::new(stream), service)
        .await
    {
        debug!("tunnel connection error: {error}");
    }
    served.load(Ordering::Relaxed)
}

/// Counts an open tunnel in the status for as long as it lives.
struct OpenConnection<'a> {
    status: &'a watch::Sender<UsbStatus>,
    device_id: u64,
}

impl<'a> OpenConnection<'a> {
    fn new(status: &'a watch::Sender<UsbStatus>, device_id: u64) -> Self {
        adjust_open_connections(status, device_id, true);
        Self { status, device_id }
    }
}

impl Drop for OpenConnection<'_> {
    fn drop(&mut self) {
        adjust_open_connections(self.status, self.device_id, false);
    }
}

fn adjust_open_connections(status: &watch::Sender<UsbStatus>, device_id: u64, opened: bool) {
    status.send_if_modified(|s| {
        let Some(device) = s.devices.iter_mut().find(|d| d.device_id == device_id) else {
            return false;
        };
        if opened {
            device.open_connections += 1;
        } else {
            device.open_connections = device.open_connections.saturating_sub(1);
        }
        true
    });
}

struct Backoff {
    min: Duration,
    max: Duration,
    next: Duration,
}

impl Backoff {
    fn new(min: Duration, max: Duration) -> Self {
        Self {
            min,
            max,
            next: min,
        }
    }

    fn reset(&mut self) {
        self.next = self.min;
    }

    fn next_delay(&mut self) -> Duration {
        let delay = self.next;
        self.next = (self.next * 2).min(self.max);
        delay
    }
}

// The transport tests need a running transport, which Windows does not have yet.
#[cfg(all(test, not(windows)))]
mod tests;

#[cfg(all(test, windows))]
mod windows_tests {
    use super::*;

    #[tokio::test]
    async fn reports_unsupported_on_windows() {
        let (status_tx, status) = watch::channel(UsbStatus::default());
        let (_shutdown, shutdown_rx) = tokio::sync::oneshot::channel();
        run_usb_transport(
            ServerConfig::new("."),
            UsbOptions::default(),
            shutdown_rx,
            Some(status_tx),
        )
        .await
        .unwrap();
        assert_eq!(status.borrow().service, UsbServiceState::Unsupported);
    }
}
