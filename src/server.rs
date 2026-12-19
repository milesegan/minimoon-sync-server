use crate::bonjour::{default_display_name, Advertisement, Advertiser};
use crate::data::{
    iter_files_with_options, resolve_syncable_file_path_with_options, FileAccessOptions,
};
use crate::identity::resolve_server_id;
use crate::network;
use anyhow::Result;
use axum::extract::{RawQuery, State};
use axum::http::{header, Method, StatusCode};
use axum::{response::IntoResponse, routing::get, Json, Router};
use percent_encoding::percent_decode_str;
use std::net::{Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::oneshot::{Receiver, Sender};
use tower_http::cors::{Any, CorsLayer};
use tower_http::{services::ServeDir, trace::TraceLayer};
use tracing::debug;
use uuid::Uuid;

#[derive(Clone, Debug)]
pub struct ServerConfig {
    pub root_dir: PathBuf,
    pub selected_roots: Vec<String>,
    pub port: u16,
    pub allow_top_level_directory_symlinks: bool,
    pub advertise: bool,
    pub server_name: Option<String>,
    pub server_id: Option<Uuid>,
    pub data_dir: Option<PathBuf>,
}

impl ServerConfig {
    pub fn new(root_dir: impl Into<PathBuf>) -> Self {
        Self {
            root_dir: root_dir.into(),
            selected_roots: Vec::new(),
            port: network::listen_port(),
            allow_top_level_directory_symlinks: false,
            advertise: true,
            server_name: None,
            server_id: None,
            data_dir: None,
        }
    }

    pub fn with_selected_roots(mut self, selected_roots: Vec<String>) -> Self {
        self.selected_roots = selected_roots;
        self
    }

    pub fn with_port(mut self, port: u16) -> Self {
        self.port = port;
        self
    }

    pub fn with_allow_top_level_directory_symlinks(mut self, allow: bool) -> Self {
        self.allow_top_level_directory_symlinks = allow;
        self
    }

    pub fn with_advertise(mut self, advertise: bool) -> Self {
        self.advertise = advertise;
        self
    }

    pub fn with_server_name(mut self, server_name: impl Into<String>) -> Self {
        self.server_name = Some(server_name.into());
        self
    }

    pub fn with_server_id(mut self, server_id: Uuid) -> Self {
        self.server_id = Some(server_id);
        self
    }

    pub fn with_data_dir(mut self, data_dir: impl Into<PathBuf>) -> Self {
        self.data_dir = Some(data_dir.into());
        self
    }

    fn includes(&self, path: &str) -> bool {
        self.selected_roots.is_empty()
            || self
                .selected_roots
                .iter()
                .any(|root| Path::new(path).starts_with(root))
    }

    fn file_access_options(&self) -> FileAccessOptions {
        FileAccessOptions {
            allow_top_level_directory_symlinks: self.allow_top_level_directory_symlinks,
        }
    }
}

fn start_bonjour_advertiser(config: &ServerConfig, port: u16) -> Option<Advertiser> {
    start_bonjour_advertiser_with(config, port, Advertiser::new)
}

fn start_bonjour_advertiser_with(
    config: &ServerConfig,
    port: u16,
    create_advertiser: impl FnOnce() -> Result<Advertiser>,
) -> Option<Advertiser> {
    if !config.advertise {
        return None;
    }

    let server_id = resolve_server_id(config.server_id, config.data_dir.as_deref());
    let name = config
        .server_name
        .as_deref()
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .map(ToOwned::to_owned)
        .unwrap_or_else(default_display_name);
    let advertisement = Advertisement {
        server_id,
        name,
        port,
    };

    let mut advertiser = match create_advertiser() {
        Ok(advertiser) => advertiser,
        Err(error) => {
            tracing::warn!("Bonjour advertisement unavailable: {error:#}");
            return None;
        }
    };

    if let Err(error) = advertiser.advertise(&advertisement) {
        tracing::warn!("failed to advertise over Bonjour: {error:#}");
        return None;
    }

    Some(advertiser)
}

async fn stop_advertiser(advertiser: Arc<Mutex<Option<Advertiser>>>) {
    let taken = advertiser.lock().unwrap_or_else(|e| e.into_inner()).take();
    if let Some(advertiser) = taken {
        let _ = tokio::task::spawn_blocking(move || drop(advertiser)).await;
    }
}

/// Ensures an abandoned or cancelled `run_server` task offloads Bonjour teardown to the
/// blocking pool instead of stalling a Tokio worker thread.
struct AdvertiserSlot(Arc<Mutex<Option<Advertiser>>>);

impl AdvertiserSlot {
    fn new(advertiser: Option<Advertiser>) -> Self {
        Self(Arc::new(Mutex::new(advertiser)))
    }

    fn handle(&self) -> Arc<Mutex<Option<Advertiser>>> {
        self.0.clone()
    }

    async fn stop(&self) {
        stop_advertiser(self.0.clone()).await;
    }
}

impl Drop for AdvertiserSlot {
    fn drop(&mut self) {
        let taken = self.0.lock().unwrap_or_else(|e| e.into_inner()).take();
        if let Some(advertiser) = taken {
            if let Ok(handle) = tokio::runtime::Handle::try_current() {
                handle.spawn_blocking(move || drop(advertiser));
            } else {
                drop(advertiser);
            }
        }
    }
}

async fn shutdown_signal(signal: Receiver<bool>, advertiser: Arc<Mutex<Option<Advertiser>>>) {
    let _ = signal.await;
    // Withdraw before axum closes the listener so a restarting server cannot
    // race its fresh advertisement against our goodbye packet.
    stop_advertiser(advertiser).await;
}

pub async fn run_server(
    config: ServerConfig,
    shutdown: Receiver<bool>,
    on_ready: Option<Sender<Result<SocketAddr, String>>>,
) -> Result<()> {
    run_server_inner(config, shutdown, on_ready, true).await
}

/// Start LAN sharing without retrying a busy port when another transport is available.
pub async fn run_server_without_retry(
    config: ServerConfig,
    shutdown: Receiver<bool>,
    on_ready: Option<Sender<Result<SocketAddr, String>>>,
) -> Result<()> {
    run_server_inner(config, shutdown, on_ready, false).await
}

async fn run_server_inner(
    config: ServerConfig,
    shutdown: Receiver<bool>,
    on_ready: Option<Sender<Result<SocketAddr, String>>>,
    retry_busy_port: bool,
) -> Result<()> {
    if config.root_dir.as_os_str().is_empty() {
        return Ok(());
    }

    let app = with_http_layers(build_router(config.clone()));

    let advertised_ip = match network::preferred_bind_ip() {
        Ok(ip) => ip,
        Err(e) => {
            let message =
                "Private LAN sharing is unavailable. Connect to Wi-Fi or Ethernet on your local network.".to_string();
            eprintln!("Failed to determine private LAN bind address: {e}");
            if let Some(tx) = on_ready {
                let _ = tx.send(Err(message));
            }
            return Ok(());
        }
    };
    let bind_addr = SocketAddr::from((Ipv4Addr::UNSPECIFIED, config.port));

    let listener = loop {
        match tokio::net::TcpListener::bind(bind_addr).await {
            Ok(listener) => break listener,
            Err(e) => {
                if retry_busy_port && e.kind() == std::io::ErrorKind::AddrInUse {
                    eprintln!(
                        "Port {} on all IPv4 interfaces is in use, retrying in 100ms...",
                        config.port
                    );
                    tokio::time::sleep(Duration::from_millis(100)).await;
                    continue;
                }
                eprintln!("Failed to bind to {bind_addr}: {e}");
                if let Some(tx) = on_ready {
                    let _ = tx.send(Err(format!(
                        "Could not start local sharing on all IPv4 interfaces at port {}",
                        config.port,
                    )));
                }
                return Ok(());
            }
        }
    };

    let bound_addr = listener.local_addr()?;
    let advertised_addr = SocketAddr::from((advertised_ip, bound_addr.port()));

    let config_for_bonjour = config.clone();
    let bound_port = bound_addr.port();
    let advertiser = tokio::task::spawn_blocking(move || {
        start_bonjour_advertiser(&config_for_bonjour, bound_port)
    })
    .await
    .unwrap_or_else(|error| {
        tracing::warn!("failed to initialize Bonjour advertisement: {error}");
        None
    });
    let advertiser = AdvertiserSlot::new(advertiser);

    if let Some(tx) = on_ready {
        let _ = tx.send(Ok(advertised_addr));
    }

    let serve_result = axum::serve(listener, app)
        .with_graceful_shutdown(shutdown_signal(shutdown, advertiser.handle()))
        .await;
    advertiser.stop().await;
    serve_result?;

    Ok(())
}

async fn list_files_handler(State(config): State<Arc<ServerConfig>>) -> impl IntoResponse {
    // A partial listing could turn a read failure into a deletion plan. Fail the request
    // without taking down the tunnel worker or blocking other devices during the scan.
    let listing = tokio::task::spawn_blocking(move || -> Result<_> {
        let mut files = Vec::new();
        for entry in iter_files_with_options(&config.root_dir, config.file_access_options())? {
            let file = entry?;
            if config.includes(&file.path) {
                files.push(file);
            }
        }
        Ok(files)
    })
    .await
    .map_err(anyhow::Error::from)
    .and_then(|result| result);
    listing.map(Json).map_err(|error| {
        tracing::warn!("could not list shared files: {error:#}");
        StatusCode::SERVICE_UNAVAILABLE
    })
}

fn extract_path_param(raw_query: Option<&str>) -> Option<String> {
    // Parse `path=...` from the raw query string using pure percent-decoding.
    // We deliberately avoid form-decoding (which maps `+` → space) because
    // filenames can legitimately contain `+` characters.
    raw_query?.split('&').find_map(|kv| {
        let value = kv.strip_prefix("path=")?;
        Some(percent_decode_str(value).decode_utf8_lossy().into_owned())
    })
}

async fn download_file_query_handler(
    State(config): State<Arc<ServerConfig>>,
    RawQuery(raw_query): RawQuery,
) -> impl IntoResponse {
    let path = match extract_path_param(raw_query.as_deref()) {
        Some(p) => p,
        None => return StatusCode::BAD_REQUEST.into_response(),
    };

    download_file(&config, path).await
}

async fn download_file(config: &ServerConfig, path: String) -> axum::response::Response {
    if !config.includes(&path) {
        return StatusCode::NOT_FOUND.into_response();
    }
    debug!("download request for path: {:?}", path);
    let resolved_path = match resolve_syncable_file_path_with_options(
        &config.root_dir,
        &path,
        config.file_access_options(),
    ) {
        Ok(path) => path,
        Err(e) => {
            debug!("download rejected for {:?}: {}", path, e);
            return StatusCode::NOT_FOUND.into_response();
        }
    };

    match tokio::fs::read(&resolved_path).await {
        Ok(data) => {
            debug!("serving {} bytes from {:?}", data.len(), resolved_path);
            ([(header::CONTENT_TYPE, "application/octet-stream")], data).into_response()
        }
        Err(e) => {
            debug!("failed to read file {:?}: {}", resolved_path, e);
            StatusCode::NOT_FOUND.into_response()
        }
    }
}

/// The router with the layers every transport serves it with.
pub(crate) fn with_http_layers(router: Router) -> Router {
    let cors = CorsLayer::new()
        .allow_methods([Method::GET])
        .allow_origin(Any);

    router.layer(cors).layer(TraceLayer::new_for_http())
}

pub fn build_router(config: ServerConfig) -> Router {
    // Deprecated: retained for older clients that still request /file/<path>.
    // New clients should download through /file-by-path?path=..., and this route
    // will be removed in a future update.
    if config.selected_roots.is_empty() {
        let deprecated_file_service = ServeDir::new(config.root_dir.clone());
        return sync_router(config).nest_service("/file", deprecated_file_service);
    }

    // An unrestricted static service would bypass the selected roots.
    let legacy = Arc::new(config.clone());
    sync_router(config).route(
        "/file/{*path}",
        get(
            move |axum::extract::Path(path): axum::extract::Path<String>| async move {
                download_file(&legacy, path).await
            },
        ),
    )
}

/// Only LAN needs the legacy static file service.
pub(crate) fn sync_router(config: ServerConfig) -> Router {
    Router::new()
        .route("/file-by-path", get(download_file_query_handler))
        .route("/files", get(list_files_handler))
        .with_state(Arc::new(config))
}

#[cfg(test)]
mod tests {
    use super::{build_router, extract_path_param, run_server, ServerConfig};
    use axum::body::{to_bytes, Body};
    use axum::http::Request;
    use std::fs;
    use std::time::{SystemTime, UNIX_EPOCH};
    use tokio::sync::oneshot;
    use tower::util::ServiceExt;

    fn temp_test_dir(prefix: &str) -> std::path::PathBuf {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path = std::env::temp_dir().join(format!("minimoon-sync-server-{prefix}-{unique}"));
        fs::create_dir_all(&path).unwrap();
        path
    }

    #[tokio::test]
    async fn selection_matches_whole_paths_on_listing_and_downloads() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("Music [2026]");
        for album in ["Album", "Album Live"] {
            fs::create_dir_all(root.join(album)).unwrap();
            fs::write(root.join(album).join("track.mp3"), "hello").unwrap();
        }
        let app = build_router(ServerConfig::new(root).with_selected_roots(vec!["Album".into()]));
        for (uri, status) in [
            ("/files", 200),
            ("/file-by-path?path=Album/track.mp3", 200),
            ("/file-by-path?path=Album%20Live/track.mp3", 404),
            ("/file/Album/track.mp3", 200),
            ("/file/Album%20Live/track.mp3", 404),
        ] {
            let request = Request::builder().uri(uri).body(Body::empty()).unwrap();
            let response = app.clone().oneshot(request).await.unwrap();
            assert_eq!(response.status(), status, "{uri}");
            if uri == "/files" {
                let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
                let listing = String::from_utf8(body.to_vec()).unwrap();
                assert!(listing.contains("Album/track.mp3"));
                assert!(!listing.contains("Album Live"));
            }
        }
    }

    #[test]
    fn extract_path_param_treats_plus_as_literal() {
        assert_eq!(
            extract_path_param(Some("path=A+B.mp3")),
            Some("A+B.mp3".to_string())
        );
    }

    #[test]
    fn extract_path_param_percent_decodes_spaces() {
        assert_eq!(
            extract_path_param(Some("path=A%20B.mp3")),
            Some("A B.mp3".to_string())
        );
    }

    #[test]
    fn extract_path_param_handles_missing_path_key() {
        assert_eq!(extract_path_param(Some("other=foo")), None);
        assert_eq!(extract_path_param(None), None);
    }

    #[test]
    fn extract_path_param_finds_path_key_not_first() {
        assert_eq!(
            extract_path_param(Some("other=foo&path=test.mp3")),
            Some("test.mp3".to_string())
        );
    }

    #[test]
    fn extract_path_param_percent_decodes_equals_in_filename() {
        // "a=b.mp3" encoded as "a%3Db.mp3" — we decode *after*
        // splitting on '=', so the real '=' in the filename is preserved.
        assert_eq!(
            extract_path_param(Some("path=a%3Db.mp3")),
            Some("a=b.mp3".to_string())
        );
    }

    #[tokio::test]
    async fn file_by_path_returns_file_contents_for_encoded_query_paths() {
        let root = temp_test_dir("download");
        let nested_dir = root.join("Albums");
        fs::create_dir_all(&nested_dir).unwrap();
        let file_path = nested_dir.join("track #1?.opus");
        fs::write(&file_path, "hello").unwrap();

        let app = build_router(ServerConfig::new(&root));
        let request: Request<Body> = Request::builder()
            .uri("/file-by-path?path=Albums%2Ftrack%20%231%3F.opus")
            .body(Body::empty())
            .unwrap();
        let response = app.oneshot(request).await.unwrap();

        assert_eq!(response.status(), 200);
        let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        assert_eq!(body.as_ref(), b"hello");
        let _ = fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn file_by_path_treats_plus_as_literal_not_space() {
        let root = temp_test_dir("plus");
        fs::write(root.join("A+B.mp3"), "hello").unwrap();

        let app = build_router(ServerConfig::new(&root));
        // `+` in the query value must resolve to the file named "A+B.mp3",
        // not "A B.mp3" (which would be the form-decode interpretation).
        let request: Request<Body> = Request::builder()
            .uri("/file-by-path?path=A+B.mp3")
            .body(Body::empty())
            .unwrap();
        let response = app.oneshot(request).await.unwrap();

        assert_eq!(response.status(), 200);
        let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        assert_eq!(body.as_ref(), b"hello");
        let _ = fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn file_by_path_rejects_parent_directory_traversal() {
        let root = temp_test_dir("traversal");
        let app = build_router(ServerConfig::new(&root));
        let request: Request<Body> = Request::builder()
            .uri("/file-by-path?path=..%2Fsecret.opus")
            .body(Body::empty())
            .unwrap();
        let response = app.oneshot(request).await.unwrap();

        assert_eq!(response.status(), 404);
        let _ = fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn file_by_path_rejects_empty_path_value() {
        let root = temp_test_dir("empty-path");
        fs::write(root.join("track.mp3"), "hello").unwrap();

        let app = build_router(ServerConfig::new(&root));
        let request: Request<Body> = Request::builder()
            .uri("/file-by-path?path=")
            .body(Body::empty())
            .unwrap();
        let response = app.oneshot(request).await.unwrap();

        assert_eq!(response.status(), 404);
        let _ = fs::remove_dir_all(root);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn file_by_path_rejects_top_level_directory_symlinks_by_default() {
        use std::os::unix::fs::symlink;

        let root = temp_test_dir("symlink-default");
        let outside = temp_test_dir("symlink-default-outside");
        fs::write(outside.join("track.mp3"), "hello").unwrap();
        symlink(&outside, root.join("Artist")).unwrap();

        let app = build_router(ServerConfig::new(&root));
        let request: Request<Body> = Request::builder()
            .uri("/file-by-path?path=Artist%2Ftrack.mp3")
            .body(Body::empty())
            .unwrap();
        let response = app.oneshot(request).await.unwrap();

        assert_eq!(response.status(), 404);
        let _ = fs::remove_dir_all(root);
        let _ = fs::remove_dir_all(outside);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn file_by_path_allows_top_level_directory_symlinks_when_enabled() {
        use std::os::unix::fs::symlink;

        let root = temp_test_dir("symlink-enabled");
        let outside = temp_test_dir("symlink-enabled-outside");
        fs::write(outside.join("track.mp3"), "hello").unwrap();
        symlink(&outside, root.join("Artist")).unwrap();

        let app =
            build_router(ServerConfig::new(&root).with_allow_top_level_directory_symlinks(true));
        let request: Request<Body> = Request::builder()
            .uri("/file-by-path?path=Artist%2Ftrack.mp3")
            .body(Body::empty())
            .unwrap();
        let response = app.oneshot(request).await.unwrap();

        assert_eq!(response.status(), 200);
        let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        assert_eq!(body.as_ref(), b"hello");
        let _ = fs::remove_dir_all(root);
        let _ = fs::remove_dir_all(outside);
    }

    #[tokio::test]
    async fn busy_port_reports_failure_without_blocking_usb_startup() {
        let listener = tokio::net::TcpListener::bind("0.0.0.0:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let (_shutdown_tx, shutdown_rx) = oneshot::channel();
        let (ready_tx, ready_rx) = oneshot::channel();
        let server = super::run_server_without_retry(
            ServerConfig::new(".").with_port(port).with_advertise(false),
            shutdown_rx,
            Some(ready_tx),
        );
        tokio::time::timeout(std::time::Duration::from_secs(2), server)
            .await
            .expect("busy LAN port should not retry")
            .unwrap();
        assert!(ready_rx
            .await
            .unwrap()
            .unwrap_err()
            .contains(&port.to_string()));
    }

    #[tokio::test]
    async fn run_server_serves_files_on_advertised_and_loopback_addresses() {
        let root = temp_test_dir("integration");
        fs::write(root.join("track.mp3"), "hello").unwrap();

        let (shutdown_tx, shutdown_rx) = oneshot::channel();
        let (ready_tx, ready_rx) = oneshot::channel();
        let task = tokio::spawn(run_server(
            ServerConfig::new(&root).with_port(0).with_advertise(false),
            shutdown_rx,
            Some(ready_tx),
        ));

        let addr = ready_rx.await.unwrap().unwrap();
        assert!(!addr.ip().is_unspecified());

        let response: Vec<crate::FileInfo> = reqwest::get(format!("http://{addr}/files"))
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(response.len(), 1);
        assert_eq!(response[0].path, "track.mp3");

        let body = reqwest::get(format!(
            "http://127.0.0.1:{}/file-by-path?path=track.mp3",
            addr.port()
        ))
        .await
        .unwrap()
        .bytes()
        .await
        .unwrap();
        assert_eq!(body.as_ref(), b"hello");

        let _ = shutdown_tx.send(true);
        task.await.unwrap().unwrap();
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn server_config_defaults_and_builders() {
        let id = super::Uuid::new_v4();
        let default_config = ServerConfig::new("/music");
        assert!(default_config.advertise);
        assert_eq!(default_config.port, crate::listen_port());
        assert!(default_config.server_name.is_none());
        assert!(default_config.server_id.is_none());
        assert!(default_config.data_dir.is_none());

        let configured = default_config
            .with_advertise(false)
            .with_server_name("Living Room")
            .with_server_id(id)
            .with_data_dir("/tmp/sync-data");
        assert!(!configured.advertise);
        assert_eq!(configured.server_name.as_deref(), Some("Living Room"));
        assert_eq!(configured.server_id, Some(id));
        assert_eq!(
            configured.data_dir.as_deref(),
            Some(std::path::Path::new("/tmp/sync-data"))
        );
    }

    #[test]
    fn bonjour_startup_handles_failures_and_persists_id_without_broadcasting_on_5353() {
        let data_dir = temp_test_dir("bonjour-data");
        let config = ServerConfig::new("/music").with_data_dir(&data_dir);

        // Daemon startup error returns None gracefully instead of failing.
        let failed = super::start_bonjour_advertiser_with(&config, 41324, || {
            Err(anyhow::anyhow!("mDNS unavailable"))
        });
        assert!(failed.is_none());
        assert!(crate::server_id_path(&data_dir).is_file());

        // Unwritable data_dir still succeeds with an ephemeral id on an ephemeral mDNS port.
        let blocked_dir = data_dir.join("not-a-directory");
        fs::write(&blocked_dir, b"occupied").unwrap();
        let blocked_config = ServerConfig::new("/music").with_data_dir(&blocked_dir);
        let advertiser = super::start_bonjour_advertiser_with(&blocked_config, 41324, || {
            super::Advertiser::new_with_port(0)
        });
        assert!(advertiser.is_some());
        drop(advertiser);

        let _ = fs::remove_dir_all(data_dir);
    }

    #[tokio::test]
    async fn run_server_stops_cleanly_when_shutdown_sender_is_dropped() {
        let root = temp_test_dir("drop-shutdown");
        fs::write(root.join("track.mp3"), "hello").unwrap();

        let (shutdown_tx, shutdown_rx) = oneshot::channel();
        let (ready_tx, ready_rx) = oneshot::channel();
        let task = tokio::spawn(run_server(
            ServerConfig::new(&root).with_port(0).with_advertise(false),
            shutdown_rx,
            Some(ready_tx),
        ));

        let addr = ready_rx.await.unwrap().unwrap();
        let body = reqwest::get(format!(
            "http://127.0.0.1:{}/file-by-path?path=track.mp3",
            addr.port()
        ))
        .await
        .unwrap()
        .bytes()
        .await
        .unwrap();
        assert_eq!(body.as_ref(), b"hello");

        // Dropping the shutdown sender (like an embedding app exiting) cleanly stops the server.
        drop(shutdown_tx);
        task.await.unwrap().unwrap();
        let _ = fs::remove_dir_all(root);
    }
}
