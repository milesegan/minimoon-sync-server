//! Transport tests against a mock usbmuxd. The mock listens on loopback TCP
//! (the Windows transport), plays the device side of each tunnel through a
//! channel, and lets tests attach, detach, and refuse connections.

use super::usbmux::{self, read_message, write_message};
use super::*;
use plist::{Dictionary, Value};
use std::fs;
use std::net::SocketAddr;
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{broadcast, mpsc, oneshot};

const WAIT: Duration = Duration::from_secs(5);

struct MockUsbmuxd {
    addr: SocketAddr,
    state: Arc<MockState>,
    /// Device side of each accepted tunnel.
    tunnels: mpsc::UnboundedReceiver<TcpStream>,
}

struct MockState {
    attached: Mutex<Vec<Dictionary>>,
    events: broadcast::Sender<Dictionary>,
    /// Bumping this closes every open Listen connection, as if usbmuxd restarted.
    listen_generation: watch::Sender<u64>,
    connect_attempts: AtomicUsize,
    /// Connects to refuse before accepting, as when the app is not listening yet.
    refuse_connects: AtomicUsize,
}

impl MockUsbmuxd {
    async fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let state = Arc::new(MockState {
            attached: Mutex::new(Vec::new()),
            events: broadcast::channel(16).0,
            listen_generation: watch::channel(0).0,
            connect_attempts: AtomicUsize::new(0),
            refuse_connects: AtomicUsize::new(0),
        });
        let (tunnel_tx, tunnels) = mpsc::unbounded_channel();
        let accept_state = state.clone();
        tokio::spawn(async move {
            loop {
                let (stream, _) = listener.accept().await.unwrap();
                tokio::spawn(handle_client(
                    stream,
                    accept_state.clone(),
                    tunnel_tx.clone(),
                ));
            }
        });
        Self {
            addr,
            state,
            tunnels,
        }
    }

    fn options(&self, pool_size: usize) -> UsbOptions {
        UsbOptions {
            device_port: USB_DEVICE_PORT,
            pool_size,
            usbmuxd_addr: UsbmuxdAddr::Tcp(self.addr),
            min_backoff: Duration::from_millis(5),
            max_backoff: Duration::from_millis(20),
            usbmuxd_retry_interval: Duration::from_millis(20),
        }
    }

    fn attach(&self, device_id: u64, connection_type: &str) {
        let mut properties = Dictionary::new();
        properties.insert("ConnectionType".into(), connection_type.into());
        properties.insert("DeviceID".into(), device_id.into());
        properties.insert("SerialNumber".into(), format!("serial-{device_id}").into());
        let mut message = Dictionary::new();
        message.insert("MessageType".into(), "Attached".into());
        message.insert("DeviceID".into(), device_id.into());
        message.insert("Properties".into(), Value::Dictionary(properties));
        self.state.attached.lock().unwrap().push(message.clone());
        let _ = self.state.events.send(message);
    }

    fn detach(&self, device_id: u64) {
        self.state.attached.lock().unwrap().retain(|message| {
            message.get("DeviceID").and_then(Value::as_unsigned_integer) != Some(device_id)
        });
        let mut message = Dictionary::new();
        message.insert("MessageType".into(), "Detached".into());
        message.insert("DeviceID".into(), device_id.into());
        let _ = self.state.events.send(message);
    }

    fn restart_listeners(&self) {
        self.state.listen_generation.send_modify(|g| *g += 1);
    }

    fn connect_attempts(&self) -> usize {
        self.state.connect_attempts.load(Ordering::SeqCst)
    }

    async fn next_tunnel(&mut self) -> TcpStream {
        tokio::time::timeout(WAIT, self.tunnels.recv())
            .await
            .expect("timed out waiting for a tunnel")
            .unwrap()
    }
}

fn result(number: u64) -> Dictionary {
    let mut reply = Dictionary::new();
    reply.insert("MessageType".into(), "Result".into());
    reply.insert("Number".into(), number.into());
    reply
}

async fn handle_client(
    mut stream: TcpStream,
    state: Arc<MockState>,
    tunnels: mpsc::UnboundedSender<TcpStream>,
) {
    let Ok(request) = read_message(&mut stream).await else {
        return;
    };
    match request.get("MessageType").and_then(Value::as_string) {
        Some("Listen") => {
            let mut events = state.events.subscribe();
            let mut generation = state.listen_generation.subscribe();
            write_message(&mut stream, 1, &result(0)).await.unwrap();
            let attached = state.attached.lock().unwrap().clone();
            for message in attached {
                write_message(&mut stream, 0, &message).await.unwrap();
            }
            loop {
                tokio::select! {
                    event = events.recv() => {
                        if write_message(&mut stream, 0, &event.unwrap()).await.is_err() {
                            return;
                        }
                    }
                    _ = generation.changed() => return,
                }
            }
        }
        Some("Connect") => {
            state.connect_attempts.fetch_add(1, Ordering::SeqCst);
            assert_eq!(
                request
                    .get("PortNumber")
                    .and_then(Value::as_unsigned_integer),
                Some(u64::from(USB_DEVICE_PORT.to_be())),
                "port must be in network byte order"
            );
            let device_id = request.get("DeviceID").and_then(Value::as_unsigned_integer);
            let is_attached = state.attached.lock().unwrap().iter().any(|message| {
                message.get("DeviceID").and_then(Value::as_unsigned_integer) == device_id
            });
            if !is_attached {
                write_message(&mut stream, 1, &result(2)).await.unwrap();
                return;
            }
            let refuse = state
                .refuse_connects
                .try_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_sub(1))
                .is_ok();
            if refuse {
                write_message(&mut stream, 1, &result(3)).await.unwrap();
                return;
            }
            write_message(&mut stream, 1, &result(0)).await.unwrap();
            let _ = tunnels.send(stream);
        }
        other => panic!("unexpected request {other:?}"),
    }
}

/// Sends one request as the phone would and returns the raw response.
async fn phone_get(tunnel: &mut TcpStream, path: &str) -> String {
    let request = format!("GET {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n");
    tunnel.write_all(request.as_bytes()).await.unwrap();
    let mut response = String::new();
    tokio::time::timeout(WAIT, tunnel.read_to_string(&mut response))
        .await
        .expect("timed out waiting for a response")
        .unwrap();
    response
}

async fn wait_for(
    status: &mut watch::Receiver<UsbStatus>,
    description: &str,
    predicate: impl Fn(&UsbStatus) -> bool,
) {
    let reached = matches!(
        tokio::time::timeout(WAIT, status.wait_for(predicate)).await,
        Ok(Ok(_))
    );
    assert!(
        reached,
        "timed out waiting for {description}; last status: {:?}",
        *status.borrow()
    );
}

fn open_connections(status: &UsbStatus, device_id: u64) -> Option<usize> {
    status
        .devices
        .iter()
        .find(|d| d.device_id == device_id)
        .map(|d| d.open_connections)
}

struct Running {
    shutdown: Option<oneshot::Sender<bool>>,
    task: tokio::task::JoinHandle<Result<()>>,
    status: watch::Receiver<UsbStatus>,
    root: std::path::PathBuf,
}

impl Running {
    async fn stop(mut self) -> watch::Receiver<UsbStatus> {
        let _ = self.shutdown.take().unwrap().send(true);
        self.task.await.unwrap().unwrap();
        let _ = fs::remove_dir_all(&self.root);
        self.status
    }
}

fn start(options: UsbOptions) -> Running {
    // The clock alone is not unique enough: macOS reports microseconds and these tests run in parallel.
    static NEXT_ID: AtomicUsize = AtomicUsize::new(0);
    let unique = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
    let root = std::env::temp_dir().join(format!(
        "minimoon-sync-server-usb-{}-{unique}-{id}",
        std::process::id()
    ));
    fs::create_dir_all(root.join("Album")).unwrap();
    fs::write(root.join("Album/track.mp3"), "hello").unwrap();
    fs::write(root.join("notes.txt"), "not syncable").unwrap();

    let (status_tx, status) = watch::channel(UsbStatus::default());
    let (shutdown, shutdown_rx) = oneshot::channel();
    let task = tokio::spawn(run_usb_transport(
        ServerConfig::new(&root),
        options,
        shutdown_rx,
        Some(status_tx),
    ));
    Running {
        shutdown: Some(shutdown),
        task,
        status,
        root,
    }
}

#[tokio::test]
async fn serves_the_router_over_each_tunnel() {
    let mut mock = MockUsbmuxd::start().await;
    mock.attach(1, "USB");
    let mut running = start(mock.options(3));

    wait_for(&mut running.status, "3 open tunnels", |s| {
        open_connections(s, 1) == Some(3)
    })
    .await;
    assert!(running.status.borrow().is_connected());
    assert_eq!(
        running.status.borrow().summary(),
        "iPhone connected over USB"
    );

    let mut tunnel = mock.next_tunnel().await;
    let response = phone_get(&mut tunnel, "/files").await;
    assert!(response.starts_with("HTTP/1.1 200"), "{response}");
    assert!(response.contains(r#""path":"Album/track.mp3""#));
    assert!(!response.contains("notes.txt"), "same filtering as LAN");

    let mut tunnel = mock.next_tunnel().await;
    let response = phone_get(&mut tunnel, "/file-by-path?path=Album%2Ftrack.mp3").await;
    assert!(response.starts_with("HTTP/1.1 200"), "{response}");
    assert!(response.ends_with("hello"));

    let mut tunnel = mock.next_tunnel().await;
    let response = phone_get(&mut tunnel, "/file-by-path?path=..%2Fsecret.mp3").await;
    assert!(
        response.starts_with("HTTP/1.1 404"),
        "same path validation as LAN"
    );

    running.stop().await;
}

#[tokio::test]
async fn missing_share_fails_without_losing_the_only_worker() {
    let mut mock = MockUsbmuxd::start().await;
    mock.attach(1, "USB");
    let running = start(mock.options(1));
    let mut tunnel = mock.next_tunnel().await;
    fs::remove_dir_all(&running.root).unwrap();
    let response = phone_get(&mut tunnel, "/files").await;
    assert!(response.starts_with("HTTP/1.1 503"), "{response}");
    fs::create_dir(&running.root).unwrap();
    let mut tunnel = mock.next_tunnel().await;
    let response = phone_get(&mut tunnel, "/files").await;
    assert!(response.starts_with("HTTP/1.1 200"), "{response}");
    running.stop().await;
}

#[tokio::test]
async fn usb_session_identifies_one_share_across_tunnels() {
    let mut previous = None;
    for _ in 0..2 {
        let mut mock = MockUsbmuxd::start().await;
        mock.attach(1, "USB");
        let running = start(mock.options(3));
        let mut session = None;
        for path in [
            "/usb-session",
            "/files",
            "/file-by-path?path=Album%2Ftrack.mp3",
        ] {
            let response = phone_get(&mut mock.next_tunnel().await, path).await;
            let status = if path == "/usb-session" { 204 } else { 200 };
            assert!(
                response.starts_with(&format!("HTTP/1.1 {status}")),
                "{response}"
            );
            let header = response
                .lines()
                .find_map(|line| line.strip_prefix("x-minimoon-usb-session: "))
                .unwrap();
            let id = uuid::Uuid::parse_str(header).unwrap();
            assert_eq!(*session.get_or_insert(id), id);
        }
        assert_ne!(previous, session);
        previous = session;
        let response = phone_get(&mut mock.next_tunnel().await, "/file/notes.txt").await;
        assert!(response.starts_with("HTTP/1.1 404"));
        running.stop().await;
    }
}

#[tokio::test]
async fn tunnels_serve_several_requests_with_keep_alive() {
    let mut mock = MockUsbmuxd::start().await;
    mock.attach(1, "USB");
    let mut running = start(mock.options(1));
    let mut tunnel = mock.next_tunnel().await;

    for _ in 0..3 {
        tunnel
            .write_all(b"GET /file-by-path?path=Album%2Ftrack.mp3 HTTP/1.1\r\nHost: x\r\n\r\n")
            .await
            .unwrap();
        let mut buf = vec![0u8; 4096];
        let mut response = Vec::new();
        while !response.ends_with(b"hello") {
            let n = tokio::time::timeout(WAIT, tunnel.read(&mut buf))
                .await
                .unwrap()
                .unwrap();
            assert!(n > 0, "tunnel closed during keep-alive");
            response.extend_from_slice(&buf[..n]);
        }
    }
    assert_eq!(mock.connect_attempts(), 1);
    wait_for(&mut running.status, "tunnel still open", |s| {
        open_connections(s, 1) == Some(1)
    })
    .await;

    running.stop().await;
}

#[tokio::test]
async fn reopens_tunnels_the_phone_closes() {
    let mut mock = MockUsbmuxd::start().await;
    mock.attach(1, "USB");
    let mut running = start(mock.options(2));

    wait_for(&mut running.status, "2 open tunnels", |s| {
        open_connections(s, 1) == Some(2)
    })
    .await;

    // The phone finishes with both tunnels, one after a request and one idle.
    let mut first = mock.next_tunnel().await;
    phone_get(&mut first, "/files").await;
    drop(first);
    drop(mock.next_tunnel().await);

    // Both are replaced and the pool is back to full size.
    let replacement_a = mock.next_tunnel().await;
    let replacement_b = mock.next_tunnel().await;
    assert_eq!(mock.connect_attempts(), 4);
    wait_for(&mut running.status, "pool refilled", |s| {
        open_connections(s, 1) == Some(2)
    })
    .await;

    drop((replacement_a, replacement_b));
    running.stop().await;
}

#[tokio::test]
async fn backs_off_quietly_until_the_app_listens() {
    let mut mock = MockUsbmuxd::start().await;
    mock.state.refuse_connects.store(6, Ordering::SeqCst);
    mock.attach(1, "USB");
    let mut running = start(mock.options(1));

    wait_for(&mut running.status, "device attached", |s| {
        open_connections(s, 1).is_some()
    })
    .await;
    {
        let status = running.status.borrow();
        assert!(!status.is_connected());
        assert_eq!(
            status.summary(),
            "iPhone attached over USB. Open MiniMoon to sync over the cable."
        );
    }

    let _tunnel = mock.next_tunnel().await;
    assert_eq!(mock.connect_attempts(), 7, "six refusals, then success");
    wait_for(&mut running.status, "tunnel open", |s| {
        open_connections(s, 1) == Some(1)
    })
    .await;

    running.stop().await;
}

#[test]
fn backoff_doubles_up_to_the_limit_and_resets() {
    let mut backoff = Backoff::new(Duration::from_millis(250), Duration::from_secs(2));
    let delays: Vec<_> = (0..6).map(|_| backoff.next_delay().as_millis()).collect();
    assert_eq!(delays, [250, 500, 1000, 2000, 2000, 2000]);
    backoff.reset();
    assert_eq!(backoff.next_delay(), Duration::from_millis(250));
}

#[tokio::test]
async fn shutdown_finishes_all_workers_before_returning() {
    let mut mock = MockUsbmuxd::start().await;
    mock.attach(1, "USB");
    mock.attach(2, "USB");
    let mut running = start(mock.options(2));
    wait_for(&mut running.status, "two full pools", |s| {
        open_connections(s, 1) == Some(2) && open_connections(s, 2) == Some(2)
    })
    .await;

    let status = running.stop().await;
    assert_eq!(status.borrow().service, UsbServiceState::Stopped);
    assert!(
        status.has_changed().is_err(),
        "no worker still holds a sender"
    );
    for _ in 0..4 {
        let mut tunnel = mock.next_tunnel().await;
        assert_eq!(
            tokio::time::timeout(WAIT, tunnel.read(&mut [0]))
                .await
                .unwrap()
                .unwrap(),
            0
        );
    }
}

#[tokio::test]
async fn detach_closes_the_pool() {
    let mut mock = MockUsbmuxd::start().await;
    mock.attach(1, "USB");
    let mut running = start(mock.options(2));
    let mut a = mock.next_tunnel().await;
    let mut b = mock.next_tunnel().await;

    mock.detach(1);
    wait_for(&mut running.status, "device removed", |s| {
        s.devices.is_empty()
    })
    .await;
    for tunnel in [&mut a, &mut b] {
        let mut buf = [0u8; 1];
        let n = tokio::time::timeout(WAIT, tunnel.read(&mut buf))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(n, 0, "tunnel closed on detach");
    }

    running.stop().await;
}

#[tokio::test]
async fn ignores_network_attached_devices() {
    let mock = MockUsbmuxd::start().await;
    mock.attach(9, "Network");
    mock.attach(1, "USB");
    let mut running = start(mock.options(1));

    wait_for(&mut running.status, "USB device attached", |s| {
        open_connections(s, 1).is_some()
    })
    .await;
    assert_eq!(running.status.borrow().devices.len(), 1);

    running.stop().await;
}

#[tokio::test]
async fn recovers_when_usbmuxd_restarts() {
    let mut mock = MockUsbmuxd::start().await;
    mock.attach(1, "USB");
    let mut running = start(mock.options(1));
    let _tunnel = mock.next_tunnel().await;

    mock.restart_listeners();
    wait_for(&mut running.status, "usbmuxd marked unavailable", |s| {
        matches!(s.service, UsbServiceState::Unavailable { .. }) && s.devices.is_empty()
    })
    .await;
    wait_for(&mut running.status, "device back after reconnect", |s| {
        s.service == UsbServiceState::Available && open_connections(s, 1) == Some(1)
    })
    .await;

    running.stop().await;
}

#[tokio::test]
async fn reports_missing_usbmuxd() {
    // A socket path nobody created, so nothing can be listening there.
    let missing = std::env::temp_dir().join(format!(
        "minimoon-sync-server-no-usbmuxd-{}",
        std::process::id()
    ));
    let options = UsbOptions {
        usbmuxd_addr: UsbmuxdAddr::Unix(missing),
        usbmuxd_retry_interval: Duration::from_millis(20),
        ..UsbOptions::default()
    };
    let mut running = start(options);

    wait_for(&mut running.status, "unavailable", |s| {
        matches!(s.service, UsbServiceState::Unavailable { .. })
    })
    .await;
    let summary = running.status.borrow().summary();
    assert!(summary.contains("usbmuxd"), "{summary}");

    let status = running.stop().await;
    assert_eq!(status.borrow().service, UsbServiceState::Stopped);
    assert_eq!(status.borrow().summary(), "USB sync is off");
}

#[tokio::test]
async fn connect_reports_refusal_codes() {
    let mock = MockUsbmuxd::start().await;
    let addr = UsbmuxdAddr::Tcp(mock.addr);
    match usbmux::connect_to_device(&addr, 42, USB_DEVICE_PORT).await {
        Err(usbmux::ConnectError::Refused(usbmux::ResultCode::BadDevice)) => {}
        Err(other) => panic!("unexpected error {other}"),
        Ok(_) => panic!("unknown device should be refused"),
    }
}

#[tokio::test]
async fn gives_up_on_a_usbmuxd_that_never_answers() {
    // Accepts connections and reads requests but never replies.
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = UsbmuxdAddr::Tcp(listener.local_addr().unwrap());
    tokio::spawn(async move {
        let mut held = Vec::new();
        loop {
            let (stream, _) = listener.accept().await.unwrap();
            held.push(stream);
        }
    });
    let (connect, listen) = tokio::join!(
        tokio::time::timeout(WAIT, usbmux::connect_to_device(&addr, 1, USB_DEVICE_PORT)),
        tokio::time::timeout(WAIT, usbmux::listen(&addr)),
    );
    assert!(
        matches!(connect, Ok(Err(usbmux::ConnectError::Protocol(_)))),
        "connect should fail on its own instead of hanging"
    );
    assert!(
        matches!(listen, Ok(Err(usbmux::ConnectError::Protocol(_)))),
        "listen should fail on its own instead of hanging"
    );
}
