//! Integration tests: request mapping against a quiet session, and a real
//! WebSocket round-trip through the axum server.

use std::sync::Arc;
use std::time::Duration;

use futures::{SinkExt as _, StreamExt as _};
use librqbit::{Api, ConnectionOptions, Session, SessionOptions};
use rqbit_protocol as proto;
use rqbit_protocol::codec;
use rqbit_protocol::{ClientMessage, ServerMessage};

/// A minimal real session: no DHT, no listener, no persistence.
async fn quiet_api() -> Arc<Api> {
    let session = Session::new_with_opts(
        std::env::temp_dir(),
        SessionOptions {
            dht: None,
            persistence: None,
            listen: None,
            connect: Some(ConnectionOptions::default()),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    Arc::new(Api::new(session, None, None))
}

fn request(id: u64, req: proto::Request) -> ClientMessage {
    ClientMessage::Request { id, req }
}

/// `handle_request` maps the shared UI's API surface 1:1: the happy paths
/// return payloads and the error paths carry the right error kind.
#[tokio::test]
async fn handle_request_maps_api_surface() {
    let api = quiet_api().await;

    // Session stats: an empty session still reports speeds/uptime.
    let resp = server::handle_request(&api, proto::Request::SessionStats, None, None, None)
        .await
        .unwrap();
    assert!(matches!(resp, proto::ResponsePayload::SessionStats(_)));

    // List: empty session → empty list.
    let resp = server::handle_request(
        &api,
        proto::Request::List { with_stats: true },
        None,
        None,
        None,
    )
    .await
    .unwrap();
    match resp {
        proto::ResponsePayload::List(list) => assert!(list.torrents.is_empty()),
        other => panic!("unexpected payload: {other:?}"),
    }

    // DHT is disabled in this session → DhtDisabled error kind.
    let err = server::handle_request(&api, proto::Request::DhtStats, None, None, None)
        .await
        .unwrap_err();
    assert_eq!(err.kind, proto::ProtoErrorKind::DhtDisabled);

    // Addressing by a well-formed-but-unknown info hash → TorrentNotFound.
    let bogus = proto::TorrentId::Hash("0".repeat(40));
    let err = server::handle_request(
        &api,
        proto::Request::Details {
            torrent: bogus.clone(),
        },
        None,
        None,
        None,
    )
    .await
    .unwrap_err();
    assert_eq!(err.kind, proto::ProtoErrorKind::TorrentNotFound);

    // Actions on unknown torrents fail, but with a decodable wire error.
    let err = server::handle_request(
        &api,
        proto::Request::Action {
            torrent: bogus,
            action: proto::TorrentAction::Pause,
        },
        None,
        None,
        None,
    )
    .await
    .unwrap_err();
    assert_eq!(err.kind, proto::ProtoErrorKind::TorrentNotFound);

    // Malformed ids (bad hash length) → BadRequest.
    let err = server::handle_request(
        &api,
        proto::Request::Stats {
            torrent: proto::TorrentId::Hash("nope".into()),
        },
        None,
        None,
        None,
    )
    .await
    .unwrap_err();
    assert_eq!(err.kind, proto::ProtoErrorKind::BadRequest);
}

async fn spawn_server() -> String {
    let (addr, _port) = spawn_server_addr().await;
    format!("ws://{addr}/ws")
}

/// Spawn a `/ws` route backed by `run_connection_with_limits` so tests can
/// exercise backpressure and heartbeat timeouts in milliseconds.
async fn spawn_limited_server(
    api: Arc<Api>,
    line_broadcast: Option<librqbit::tracing_subscriber_config_utils::LineBroadcast>,
    limits: server::ConnectionLimits,
) -> (std::net::SocketAddr, tokio::task::JoinHandle<()>) {
    use axum::extract::{State, ws::WebSocketUpgrade};
    use axum::routing::get;

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let state = (server::ApiSlot::new(api), line_broadcast, limits);
    let app = axum::Router::new()
        .route(
            "/ws",
            get(
                |State((api, line_broadcast, limits)): State<_>,
                 upgrade: WebSocketUpgrade| async move {
                    upgrade.on_upgrade(move |socket| {
                        server::run_connection_with_limits(
                            socket,
                            api,
                            line_broadcast,
                            None,
                            None,
                            None,
                            limits,
                        )
                    })
                },
            ),
        )
        .with_state(state);
    let handle = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (addr, handle)
}

async fn wait_until_released(timeout: Duration, mut cond: impl FnMut() -> bool) -> bool {
    let deadline = tokio::time::Instant::now() + timeout;
    while tokio::time::Instant::now() < deadline {
        if cond() {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    cond()
}

async fn spawn_server_addr() -> (std::net::SocketAddr, tokio::task::JoinHandle<()>) {
    let api = quiet_api().await;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = app_daemon::server::router(
        app_daemon::server::ApiSlot::new(api),
        None,
        None,
        None,
        None,
    );
    let handle = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (addr, handle)
}

/// The daemon serves the embedded web client itself, on its own port at `/` —
/// the same slot the classic React webui occupies in the upstream `rqbit
/// server`, whose relative `./pkg/…` asset paths resolve to `/pkg/…`. Whether
/// the real wasm payload is embedded depends on `make web-client-build`;
/// either way the routes answer with the right content types.
#[tokio::test]
async fn web_client_is_served_by_daemon() {
    let (addr, _handle) = spawn_server_addr().await;

    let (status, body, content_type) = http_get(addr, "/").await;
    assert_eq!(status, 200);
    assert!(content_type.starts_with("text/html"));
    assert!(body.contains("rqbit"), "page should name rqbit");

    // The wasm-bindgen payload (real or placeholder) under the HTML root.
    let (status, _body, content_type) = http_get(addr, "/pkg/web_gpui.js").await;
    assert_eq!(status, 200);
    assert!(content_type.starts_with("text/javascript"));

    let (status, _body, content_type) = http_get(addr, "/pkg/web_gpui_bg.wasm").await;
    assert_eq!(status, 200);
    assert_eq!(content_type, "application/wasm");

    // Unknown paths (including the old /web root) are a clean 404.
    for path in ["/nope", "/web/"] {
        let (status, _body, _ct) = http_get(addr, path).await;
        assert_eq!(status, 404, "GET {path}");
    }
}

/// Minimal HTTP/1.1 GET over raw TCP — enough to assert status line,
/// content-type header, and body without pulling an HTTP client dependency.
async fn http_get(addr: std::net::SocketAddr, path: &str) -> (u16, String, String) {
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    let mut stream = tokio::net::TcpStream::connect(addr).await.unwrap();
    stream
        .write_all(
            format!("GET {path} HTTP/1.1\r\nHost: test\r\nConnection: close\r\n\r\n").as_bytes(),
        )
        .await
        .unwrap();
    // The body may be binary (the wasm payload); read bytes, decode the
    // header section as ASCII, and keep the body as lossy text (assertions
    // only grep for ASCII markers).
    let mut buf = Vec::new();
    stream.read_to_end(&mut buf).await.unwrap();
    let header_end = buf
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .unwrap_or(buf.len());
    let head = String::from_utf8_lossy(&buf[..header_end]).into_owned();
    let body = String::from_utf8_lossy(&buf[header_end..]).into_owned();
    let status: u16 = head
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);
    let headers = head.as_str();
    let content_type = headers
        .lines()
        .find_map(|l| {
            l.split_once(": ")
                .filter(|(name, _)| name.eq_ignore_ascii_case("content-type"))
                .map(|(_, value)| value.trim().to_string())
        })
        .unwrap_or_default();
    (status, body, content_type)
}

/// Full binary-protocol round-trip over a real WebSocket: Ping→Pong,
/// request→typed error response, and Subscribe→pushed TorrentList.
#[tokio::test]
async fn websocket_roundtrip() {
    let url = spawn_server().await;
    let (ws, _resp) = tokio_tungstenite::connect_async(&url).await.unwrap();
    let (mut write, mut read) = ws.split();

    // Ping → Pong.
    write
        .send(tokio_tungstenite::tungstenite::Message::binary(
            codec::encode_client(&ClientMessage::Ping).unwrap(),
        ))
        .await
        .unwrap();

    let mut got_pong = false;
    while !got_pong {
        let msg = read.next().await.unwrap().unwrap();
        if let tokio_tungstenite::tungstenite::Message::Binary(bytes) = msg {
            match codec::decode_server(&bytes).unwrap() {
                ServerMessage::Pong => got_pong = true,
                other => panic!("expected pong, got {other:?}"),
            }
        }
    }

    // Subscribe (session level), then expect a pushed TorrentList quickly.
    write
        .send(tokio_tungstenite::tungstenite::Message::binary(
            codec::encode_client(&ClientMessage::Subscribe { torrent: None }).unwrap(),
        ))
        .await
        .unwrap();

    let got_list = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let msg = read.next().await.unwrap().unwrap();
            let tokio_tungstenite::tungstenite::Message::Binary(bytes) = msg else {
                continue;
            };
            match codec::decode_server(&bytes).unwrap() {
                ServerMessage::Push(proto::PushUpdate::TorrentList(_)) => return true,
                _ => continue,
            }
        }
    })
    .await;
    assert!(got_list.is_ok(), "no TorrentList push within 5s");

    // A request with a correlated id → typed error response.
    write
        .send(tokio_tungstenite::tungstenite::Message::binary(
            codec::encode_client(&request(
                42,
                proto::Request::Details {
                    torrent: proto::TorrentId::Hash("0".repeat(40)),
                },
            ))
            .unwrap(),
        ))
        .await
        .unwrap();

    let mut got_response = false;
    while !got_response {
        let msg = read.next().await.unwrap().unwrap();
        let tokio_tungstenite::tungstenite::Message::Binary(bytes) = msg else {
            continue;
        };
        match codec::decode_server(&bytes).unwrap() {
            ServerMessage::Response { id, result } => {
                assert_eq!(id, 42);
                assert_eq!(
                    result.unwrap_err().kind,
                    proto::ProtoErrorKind::TorrentNotFound
                );
                got_response = true;
            }
            _ => continue, // pushes may interleave
        }
    }
}

use app_daemon::server;

/// A socket that disconnects before subscribing must still cancel its sampler
/// and writer. Otherwise both tasks wait forever and retain the whole Api.
#[tokio::test]
async fn websocket_disconnect_without_subscription_releases_api() {
    let api = quiet_api().await;
    let api_weak = Arc::downgrade(&api);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = app_daemon::server::router(
        app_daemon::server::ApiSlot::new(api),
        None,
        None,
        None,
        None,
    );
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    let (ws, _resp) = tokio_tungstenite::connect_async(format!("ws://{addr}/ws"))
        .await
        .unwrap();
    drop(ws);
    server.abort();
    let _ = server.await;

    for _ in 0..100 {
        if api_weak.upgrade().is_none() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    panic!("disconnected WebSocket retained its Api");
}

/// Session settings requests: without a backend they answer BadRequest; with
/// one, Get/Set route through it unchanged.
#[tokio::test]
async fn session_settings_flow_through_backend() {
    let api = quiet_api().await;

    // No backend configured → BadRequest.
    let err = server::handle_request(&api, proto::Request::GetSessionSettings, None, None, None)
        .await
        .unwrap_err();
    assert_eq!(err.kind, proto::ProtoErrorKind::BadRequest);

    let err = server::handle_request(
        &api,
        proto::Request::SetSessionSettings(Box::default()),
        None,
        None,
        None,
    )
    .await
    .unwrap_err();
    assert_eq!(err.kind, proto::ProtoErrorKind::BadRequest);

    struct StubBackend;
    impl server::SessionSettingsBackend for StubBackend {
        fn get(&self) -> proto::SessionSettings {
            proto::SessionSettings {
                listen_port: 4242,
                ..Default::default()
            }
        }
        fn set(
            &self,
            _settings: proto::SessionSettings,
        ) -> futures::future::BoxFuture<'static, Result<(), String>> {
            Box::pin(async { Ok(()) })
        }
    }
    let backend = StubBackend;

    let resp = server::handle_request(
        &api,
        proto::Request::GetSessionSettings,
        None,
        None,
        Some(&backend),
    )
    .await
    .unwrap();
    match resp {
        proto::ResponsePayload::SessionSettings(s) => assert_eq!(s.listen_port, 4242),
        other => panic!("unexpected payload: {other:?}"),
    }

    let resp = server::handle_request(
        &api,
        proto::Request::SetSessionSettings(Box::default()),
        None,
        None,
        Some(&backend),
    )
    .await
    .unwrap();
    assert!(matches!(resp, proto::ResponsePayload::Empty));
}

/// The standalone daemon's settings backend: Set stops the old session,
/// rebuilds it from the new settings and swaps the shared Api slot, so
/// `get` afterwards reflects the change and the slot hands out the new Api.
#[tokio::test]
async fn daemon_settings_backend_rebuilds_session() {
    use app_daemon::server::SessionSettingsBackend as _;
    use app_daemon::{DaemonSettingsBackend, start_session};
    use librqbit::tracing_subscriber_config_utils::{InitLoggingOptions, init_logging};

    let init_logging = Arc::new(
        init_logging(InitLoggingOptions {
            default_rust_log_value: Some("warn"),
            log_file: None,
            log_file_rust_log: None,
            log_file_json: false,
        })
        .unwrap(),
    );

    let download_folder = std::env::temp_dir().join("rqbit-ws-settings-original");
    let daemon = start_session(download_folder.clone(), None, true, init_logging.clone())
        .await
        .unwrap();

    let backend =
        DaemonSettingsBackend::new(daemon.api.clone(), daemon.settings.clone(), init_logging);

    // Get mirrors the settings the session was started from.
    let current = backend.get();
    assert_eq!(
        current.default_download_folder,
        download_folder.to_string_lossy()
    );
    assert!(!current.dht_enabled);

    // Set with a new download folder rebuilds the session in place.
    let new_folder = std::env::temp_dir().join("rqbit-ws-settings-changed");
    let mut updated = current.clone();
    updated.default_download_folder = new_folder.to_string_lossy().into_owned();
    backend.set(updated).await.unwrap();

    let api = daemon.api.get();
    assert_eq!(
        api.session().default_output_folder(),
        new_folder,
        "the slot must hand out the rebuilt session"
    );
    assert_eq!(
        backend.get().default_download_folder,
        new_folder.to_string_lossy()
    );

    // Reject an empty download folder without touching the session.
    let mut bad = backend.get();
    bad.default_download_folder = "  ".into();
    assert!(backend.set(bad).await.is_err());
    assert_eq!(api.session().default_output_folder(), new_folder);

    daemon.api.get().session().stop().await;
}

/// A client that completes the WebSocket handshake and then goes silent
/// (never answering transport Pings, like a half-open peer) must be probed
/// and disconnected once the idle deadline passes, releasing its Api.
#[tokio::test]
async fn websocket_half_open_client_is_disconnected() {
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

    let api = quiet_api().await;
    let api_weak = Arc::downgrade(&api);
    let (addr, server) = spawn_limited_server(
        api,
        None,
        server::ConnectionLimits {
            outbound_capacity: 8,
            heartbeat_interval: Duration::from_millis(20),
            client_idle_timeout: Duration::from_millis(60),
            write_timeout: Duration::from_millis(50),
        },
    )
    .await;

    let mut stream = tokio::net::TcpStream::connect(addr).await.unwrap();
    stream
        .write_all(
            format!(
                "GET /ws HTTP/1.1\r\nHost: {addr}\r\nUpgrade: websocket\r\n\
                 Connection: Upgrade\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\
                 Sec-WebSocket-Version: 13\r\n\r\n"
            )
            .as_bytes(),
        )
        .await
        .unwrap();

    let mut head = Vec::new();
    let mut byte = [0u8; 1];
    while !head.ends_with(b"\r\n\r\n") {
        stream.read_exact(&mut byte).await.unwrap();
        head.push(byte[0]);
    }
    let head = String::from_utf8_lossy(&head);
    assert!(head.starts_with("HTTP/1.1 101"), "handshake failed: {head}");

    // Hold the raw socket open without answering Pings; the server must close
    // it (EOF or reset) rather than leaving the connection half-open.
    let closed = tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            match stream.read(&mut byte).await {
                Ok(0) | Err(_) => return,
                Ok(_) => continue, // drain the server's transport Pings
            }
        }
    })
    .await;
    assert!(closed.is_ok(), "half-open client was not disconnected");
    server.abort();
    let _ = server.await;
    assert!(
        wait_until_released(Duration::from_secs(1), || api_weak.upgrade().is_none()).await,
        "half-open WebSocket retained its Api"
    );
}

/// A responsive client (answering transport Pings and sending protocol Pings)
/// stays connected across multiple heartbeat/idle windows, and protocol-level
/// Ping→Pong remains intact alongside transport Ping/Pong.
#[tokio::test]
async fn websocket_responsive_client_survives_heartbeats() {
    let api = quiet_api().await;
    let (addr, server) = spawn_limited_server(
        api,
        None,
        server::ConnectionLimits {
            outbound_capacity: 8,
            heartbeat_interval: Duration::from_millis(20),
            client_idle_timeout: Duration::from_millis(80),
            write_timeout: Duration::from_secs(1),
        },
    )
    .await;

    let (ws, _resp) = tokio_tungstenite::connect_async(format!("ws://{addr}/ws"))
        .await
        .unwrap();
    let (mut write, mut read) = ws.split();

    let mut transport_pings = 0u32;
    let mut protocol_pong = false;
    let mut sent_protocol_ping = false;
    let started = tokio::time::Instant::now();
    while started.elapsed() < Duration::from_millis(250) {
        let next = tokio::time::timeout(Duration::from_millis(150), read.next())
            .await
            .expect("responsive client was disconnected by idle timeout")
            .expect("websocket stream ended unexpectedly")
            .expect("websocket read error");
        match next {
            tokio_tungstenite::tungstenite::Message::Ping(_) => {
                transport_pings += 1;
                write.flush().await.unwrap();
                if !sent_protocol_ping {
                    sent_protocol_ping = true;
                    write
                        .send(tokio_tungstenite::tungstenite::Message::binary(
                            codec::encode_client(&ClientMessage::Ping).unwrap(),
                        ))
                        .await
                        .unwrap();
                }
            }
            tokio_tungstenite::tungstenite::Message::Binary(bytes) => {
                if matches!(codec::decode_server(&bytes).unwrap(), ServerMessage::Pong) {
                    protocol_pong = true;
                }
            }
            other => panic!("unexpected frame: {other:?}"),
        }
    }
    assert!(
        transport_pings > 0,
        "server never probed with transport Ping"
    );
    assert!(protocol_pong, "protocol Ping was not answered with Pong");
    server.abort();
    let _ = server.await;
}

/// A client that stops reading while subscribed to high-volume pushes must be
/// disconnected (bounded queue + write timeout) instead of buffering frames
/// without bound, and its session/actor resources must be released.
#[tokio::test]
async fn websocket_slow_client_is_disconnected_when_queue_fills() {
    let api = quiet_api().await;
    let api_weak = Arc::downgrade(&api);
    let (logs_tx, _logs_rx) = tokio::sync::broadcast::channel(256);
    let (addr, server) = spawn_limited_server(
        api,
        Some(logs_tx.clone()),
        server::ConnectionLimits {
            outbound_capacity: 4,
            heartbeat_interval: Duration::from_secs(5),
            client_idle_timeout: Duration::from_secs(10),
            write_timeout: Duration::from_millis(50),
        },
    )
    .await;

    let (ws, _resp) = tokio_tungstenite::connect_async(format!("ws://{addr}/ws"))
        .await
        .unwrap();
    let (mut write, mut read) = ws.split();
    write
        .send(tokio_tungstenite::tungstenite::Message::binary(
            codec::encode_client(&ClientMessage::SubscribeLogs(true)).unwrap(),
        ))
        .await
        .unwrap();
    // A protocol round-trip guarantees SubscribeLogs(true) was applied.
    write
        .send(tokio_tungstenite::tungstenite::Message::binary(
            codec::encode_client(&ClientMessage::Ping).unwrap(),
        ))
        .await
        .unwrap();
    loop {
        match read.next().await.unwrap().unwrap() {
            tokio_tungstenite::tungstenite::Message::Binary(bytes) => {
                if matches!(codec::decode_server(&bytes).unwrap(), ServerMessage::Pong) {
                    break;
                }
            }
            _ => continue,
        }
    }

    // Flood pushes while the client holds its socket open without reading.
    // 64 * 32 KiB exceeds loopback buffers and the 4-frame outbound queue.
    let chunk = bytes::Bytes::from(vec![b'x'; 32 * 1024]);
    for _ in 0..64 {
        let _ = logs_tx.send(chunk.clone());
    }

    // Keep the client socket open without reading so the disconnect must come
    // from the server's bounded-queue / write-timeout policy, not a peer close.
    tokio::time::sleep(Duration::from_millis(300)).await;
    let closed = tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            match read.next().await {
                None
                | Some(Err(_))
                | Some(Ok(tokio_tungstenite::tungstenite::Message::Close(_))) => break,
                Some(Ok(_)) => continue,
            }
        }
    })
    .await;
    assert!(
        closed.is_ok(),
        "stalled client was not disconnected by server"
    );
    drop((write, read));

    server.abort();
    let _ = server.await;
    assert!(
        wait_until_released(Duration::from_secs(1), || api_weak.upgrade().is_none()).await,
        "stalled WebSocket retained its Api"
    );
}
