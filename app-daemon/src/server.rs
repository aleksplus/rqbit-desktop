//! WebSocket protocol server: one connection = one actor.
//!
//! Requests are dispatched straight to `librqbit::Api` (the Rust layer —
//! the REST handlers are not involved). Pushes are produced by a sampler
//! task that re-reads the subscribed state, encodes it to wire bytes, and
//! sends only when the bytes changed: torrent stats (speeds, progress)
//! change continuously, so event hooks alone would not carry live updates,
//! while a change-diff avoids sending static state every tick.

use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;

use axum::extract::ws::{Message as WsMessage, WebSocket};
use bytes::Bytes;
use futures::{SinkExt as _, StreamExt as _};
use librqbit::Api;
use librqbit::api::{ApiTorrentListOpts, PeerStatsFilter, PeerStatsFilterState};
use librqbit::tracing_subscriber_config_utils::LineBroadcast;
use rqbit_protocol as proto;
use rqbit_protocol::codec;
use rqbit_protocol::conv;
use rqbit_protocol::types::TorrentList;
use rqbit_protocol::{
    AddSource, ClientMessage, CustomColumnsState, PushUpdate, Request, ResponsePayload,
    ServerMessage,
};
use tokio::sync::{broadcast, mpsc, watch};

use crate::artwork::ArtworkProvider;
use crate::columns::ColumnsProvider;

/// How often subscribed state is sampled for pushes.
const PUSH_INTERVAL: Duration = Duration::from_millis(500);

/// Maximum number of outbound frames buffered for one client. When a slow or
/// stalled client fills this queue, the connection is disconnected rather
/// than allowed to buffer unboundedly.
const OUTBOUND_QUEUE_CAPACITY: usize = 64;

/// How often the server sends a WebSocket Ping to probe an idle client.
const HEARTBEAT_INTERVAL: Duration = Duration::from_secs(15);

/// How long without any inbound frame (a transport Pong, request, or protocol
/// Ping) before a silent client is treated as half-open and disconnected.
const CLIENT_IDLE_TIMEOUT: Duration = Duration::from_secs(45);

/// Maximum time to write a single frame before disconnecting a stalled client.
const WRITE_TIMEOUT: Duration = Duration::from_secs(10);

/// Per-connection buffering and liveness limits. [`Default`] is used in
/// production; tests can shorten the timeouts and shrink the queue.
#[doc(hidden)]
#[derive(Clone, Copy, Debug)]
pub struct ConnectionLimits {
    pub outbound_capacity: usize,
    pub heartbeat_interval: Duration,
    pub client_idle_timeout: Duration,
    pub write_timeout: Duration,
}

impl Default for ConnectionLimits {
    fn default() -> Self {
        Self {
            outbound_capacity: OUTBOUND_QUEUE_CAPACITY,
            heartbeat_interval: HEARTBEAT_INTERVAL,
            client_idle_timeout: CLIENT_IDLE_TIMEOUT,
            write_timeout: WRITE_TIMEOUT,
        }
    }
}

/// Enqueue an outbound frame without blocking. If the bounded queue is full,
/// the client is too slow: signal shutdown so the connection is torn down
/// instead of buffering unboundedly or silently dropping stateful frames
/// (responses and change-diffed pushes cannot be skipped without losing sync).
fn enqueue_outbound(
    tx: &mpsc::Sender<WsMessage>,
    shutdown: &watch::Sender<bool>,
    msg: WsMessage,
) -> bool {
    match tx.try_send(msg) {
        Ok(()) => true,
        Err(mpsc::error::TrySendError::Full(_)) => {
            tracing::debug!("websocket outbound queue full; disconnecting slow client");
            shutdown.send_replace(true);
            false
        }
        Err(mpsc::error::TrySendError::Closed(_)) => false,
    }
}

/// Execute one request against the Api, decorating list/details responses
/// with hook-provided custom column values and resolved artwork when the
/// providers are present. `settings` (when present) answers the session
/// settings requests. Public so integration tests can exercise the mapping
/// without a socket.
pub async fn handle_request(
    api: &Api,
    req: Request,
    columns: Option<&ColumnsProvider>,
    artwork: Option<&ArtworkProvider>,
    settings: Option<&dyn SessionSettingsBackend>,
) -> Result<ResponsePayload, proto::ProtoError> {
    use proto::ProtoErrorKind;
    Ok(match req {
        Request::List { with_stats } => {
            let mut list =
                TorrentList::from(&api.api_torrent_list_ext(ApiTorrentListOpts { with_stats }));
            if let Some(snapshot) = columns.and_then(|c| c.snapshot()) {
                snapshot.decorate_list(&mut list);
            }
            if let Some(artwork) = artwork {
                artwork.decorate_list(&mut list);
            }
            ResponsePayload::List(Box::new(list))
        }
        Request::Details { torrent } => {
            let id = torrent.to_api()?;
            let resp = api.api_torrent_details(id).map_err(|e| {
                conv::proto_error_from_api_error(&e, ProtoErrorKind::TorrentNotFound)
            })?;
            // librqbit's details response carries no trackers; resolve them
            // from the managed torrent handle like the desktop client does.
            let mut trackers: Vec<String> = api
                .mgr_handle(id)
                .ok()
                .map(|h| h.shared().trackers.iter().map(|t| t.to_string()).collect())
                .unwrap_or_default();
            trackers.sort();
            let mut details = conv::torrent_details(&resp, trackers);
            if let Some(snapshot) = columns.and_then(|c| c.snapshot()) {
                snapshot.decorate_details(&mut details);
            }
            if let Some(artwork) = artwork {
                artwork.decorate_details(&mut details);
            }
            ResponsePayload::Details(Box::new(details))
        }
        Request::Stats { torrent } => {
            let id = torrent.to_api()?;
            let stats = api.api_stats_v1(id).map_err(|e| {
                conv::proto_error_from_api_error(&e, ProtoErrorKind::TorrentNotFound)
            })?;
            ResponsePayload::Stats(Box::new(proto::TorrentStats::from(&stats)))
        }
        Request::PeerStats { torrent } => {
            let id = torrent.to_api()?;
            let peers = api
                .api_peer_stats(
                    id,
                    PeerStatsFilter {
                        state: PeerStatsFilterState::All,
                    },
                )
                .map_err(|e| {
                    conv::proto_error_from_api_error(&e, ProtoErrorKind::TorrentNotLive)
                })?;
            ResponsePayload::PeerStats(proto::PeerStatsSnapshot::from(&peers))
        }
        Request::SessionStats => ResponsePayload::SessionStats(Box::new(
            proto::SessionStats::from(&api.api_session_stats()),
        )),
        Request::SessionInfo => ResponsePayload::SessionInfo(Box::new(proto::SessionInfo {
            default_download_folder: api
                .session()
                .default_output_folder()
                .to_string_lossy()
                .into_owned(),
        })),
        Request::DhtStats => {
            let stats = api
                .api_dht_stats()
                .map_err(|e| conv::proto_error_from_api_error(&e, ProtoErrorKind::DhtDisabled))?;
            ResponsePayload::DhtStats(proto::DhtStats::from(&stats))
        }
        Request::Action { torrent, action } => {
            let id = torrent.to_api()?;
            match action {
                proto::TorrentAction::Pause => {
                    api.api_torrent_action_pause(id).await.map_err(api_err)?;
                }
                proto::TorrentAction::Start => {
                    api.api_torrent_action_start(id).await.map_err(api_err)?;
                }
                proto::TorrentAction::Forget => {
                    api.api_torrent_action_forget(id).await.map_err(api_err)?;
                }
                proto::TorrentAction::Delete => {
                    api.api_torrent_action_delete(id).await.map_err(api_err)?;
                }
                proto::TorrentAction::UpdateOnlyFiles(files) => {
                    let files: std::collections::HashSet<usize> =
                        files.iter().map(|i| *i as usize).collect();
                    api.api_torrent_action_update_only_files(id, &files)
                        .await
                        .map_err(api_err)?;
                }
                proto::TorrentAction::CheckFiles => {
                    api.api_torrent_action_check_files(id)
                        .await
                        .map_err(api_err)?;
                }
            }
            ResponsePayload::Empty
        }
        Request::AddTorrent {
            source,
            only_files,
            overwrite,
            paused,
            list_only,
        } => {
            let add: librqbit::AddTorrent<'static> = add_source_to_add(&source);
            let opts = librqbit::AddTorrentOptions {
                only_files: only_files
                    .map(|files| files.iter().map(|i| *i as usize).collect::<Vec<usize>>()),
                overwrite,
                paused,
                list_only,
                ..Default::default()
            };
            let resp = api
                .api_add_torrent(add, Some(opts))
                .await
                .map_err(api_err)?;
            ResponsePayload::Added(Box::new(proto::ApiAddTorrent::from(&resp)))
        }
        Request::SetRustLog(value) => {
            api.api_set_rust_log(value)
                .map_err(|e| conv::proto_error_from_api_error(&e, ProtoErrorKind::Internal))?;
            ResponsePayload::Empty
        }
        Request::GetSessionSettings => {
            let backend = settings.ok_or_else(settings_unsupported)?;
            ResponsePayload::SessionSettings(Box::new(backend.get()))
        }
        Request::SetSessionSettings(boxed) => {
            let backend = settings.ok_or_else(settings_unsupported)?;
            backend
                .set(*boxed)
                .await
                .map_err(|e| proto::ProtoError::new(ProtoErrorKind::Internal, e))?;
            ResponsePayload::Empty
        }
    })
}

/// The error answered when a host provides no settings backend.
fn settings_unsupported() -> proto::ProtoError {
    proto::ProtoError::bad_request(
        "session settings are not supported by this server \
         (no settings backend configured)",
    )
}

fn add_source_to_add(source: &AddSource) -> librqbit::AddTorrent<'static> {
    match source {
        // `from_url` covers magnet and http(s) identically (same path the
        // desktop dialog uses).
        AddSource::Magnet(s) => librqbit::AddTorrent::from_url(s.clone()),
        AddSource::Url(s) => librqbit::AddTorrent::from_url(s.clone()),
        // Picked .torrent files travel the wire whole (the browser client
        // reads them through a file picker).
        AddSource::Bytes(bytes) => librqbit::AddTorrent::from_bytes(bytes.clone()),
    }
}

/// Applies session settings on behalf of the process hosting the session.
/// `app-daemon` rebuilds its own session; the desktop's bundled web view maps
/// the settings onto its config and reconfigures like the native settings
/// page does. `None` where a host doesn't support this (Get/Set answer with
/// an error).
pub trait SessionSettingsBackend: Send + Sync + 'static {
    /// The currently effective session settings.
    fn get(&self) -> proto::SessionSettings;
    /// Apply new settings (rebuilding the session). Resolves `Err` with a
    /// user-facing message when the settings are rejected.
    fn set(
        &self,
        settings: proto::SessionSettings,
    ) -> futures::future::BoxFuture<'static, Result<(), String>>;
}

/// A swappable Api handle. The connection actor and the push samplers read
/// the current Api through it per request/tick, so a settings-driven session
/// rebuild takes effect for live connections without dropping them. Hosts
/// that never rebuild (or rebuild by restarting the whole server, like the
/// desktop's bundled web view) simply never call [`ApiSlot::set`].
#[derive(Clone)]
pub struct ApiSlot(Arc<parking_lot::RwLock<Arc<Api>>>);

impl ApiSlot {
    pub fn new(api: Arc<Api>) -> Self {
        Self(Arc::new(parking_lot::RwLock::new(api)))
    }

    /// The current Api.
    pub fn get(&self) -> Arc<Api> {
        self.0.read().clone()
    }

    /// Swap in a rebuilt Api.
    pub fn set(&self, api: Arc<Api>) {
        *self.0.write() = api;
    }
}

fn api_err(e: librqbit::ApiError) -> proto::ProtoError {
    // Map by HTTP status; a 404 from an action means the torrent is gone
    // (TorrentNotFound). BadRequest remains the fallback for 400s.
    conv::proto_error_from_api_error(&e, proto::ProtoErrorKind::TorrentNotFound)
}

/// Subscription state for one connection, shared between the reader loop and
/// the push tasks.
#[derive(Default)]
struct ConnState {
    session_level: bool,
    torrents: HashSet<proto::TorrentId>,
    logs: bool,
}

/// Serve one WebSocket connection until the client or the socket goes away.
/// The Api is read through `api` (a slot) per request so a settings-driven
/// session rebuild is picked up by live connections.
pub async fn run_connection(
    socket: WebSocket,
    api: ApiSlot,
    line_broadcast: Option<LineBroadcast>,
    columns: Option<Arc<ColumnsProvider>>,
    artwork: Option<Arc<ArtworkProvider>>,
    settings: Option<Arc<dyn SessionSettingsBackend>>,
) {
    run_connection_with_limits(
        socket,
        api,
        line_broadcast,
        columns,
        artwork,
        settings,
        ConnectionLimits::default(),
    )
    .await;
}

/// [`run_connection`] with explicit buffering and liveness limits.
#[doc(hidden)]
pub async fn run_connection_with_limits(
    socket: WebSocket,
    api: ApiSlot,
    line_broadcast: Option<LineBroadcast>,
    columns: Option<Arc<ColumnsProvider>>,
    artwork: Option<Arc<ArtworkProvider>>,
    settings: Option<Arc<dyn SessionSettingsBackend>>,
    limits: ConnectionLimits,
) {
    let (mut ws_sender, mut ws_receiver) = socket.split();
    let (tx, mut rx) = mpsc::channel::<WsMessage>(limits.outbound_capacity.max(1));
    let (shutdown, mut shutdown_rx) = watch::channel(false);

    // Writer task: serialize all outgoing frames through the bounded queue.
    // A write error or a stalled socket disconnects the client promptly.
    let writer = tokio::spawn({
        let mut shutdown_rx = shutdown_rx.clone();
        let shutdown = shutdown.clone();
        async move {
            loop {
                let msg = tokio::select! {
                    biased;
                    _ = shutdown_rx.changed() => break,
                    msg = rx.recv() => match msg {
                        Some(msg) => msg,
                        None => break,
                    },
                };
                let sent = tokio::select! {
                    biased;
                    _ = shutdown_rx.changed() => break,
                    res = tokio::time::timeout(limits.write_timeout, ws_sender.send(msg)) => res,
                };
                match sent {
                    Ok(Ok(())) => {}
                    Ok(Err(e)) => {
                        tracing::debug!(error = %e, "websocket write failed");
                        break;
                    }
                    Err(_) => {
                        tracing::debug!("websocket write timed out; disconnecting stalled client");
                        break;
                    }
                }
            }
            shutdown.send_replace(true);
        }
    });

    let state = Arc::new(parking_lot::Mutex::new(ConnState::default()));
    let mut background_tasks = Vec::new();

    // Push sampler: session-level list + stats, change-diffed.
    {
        let state = state.clone();
        let api = api.clone();
        let columns = columns.clone();
        let artwork = artwork.clone();
        let tx = tx.clone();
        let shutdown = shutdown.clone();
        background_tasks.push(tokio::spawn(async move {
            let mut interval = tokio::time::interval(PUSH_INTERVAL);
            interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            let mut last_list: Vec<u8> = Vec::new();
            let mut last_stats: Vec<u8> = Vec::new();
            let mut last_columns: Vec<u8> = Vec::new();
            loop {
                interval.tick().await;
                if !state.lock().session_level {
                    continue;
                }
                // Read the Api through the slot so a session rebuild is
                // picked up by live connections.
                let api = api.get();
                let mut list = TorrentList::from(
                    &api.api_torrent_list_ext(ApiTorrentListOpts { with_stats: true }),
                );
                // Attach hook-provided custom column values and resolved
                // artwork so the change diff picks their updates up too.
                let columns_snapshot = columns.as_ref().and_then(|c| c.snapshot());
                if let Some(snapshot) = &columns_snapshot {
                    snapshot.decorate_list(&mut list);
                }
                if let Some(artwork) = &artwork {
                    artwork.decorate_list(&mut list);
                }
                if let Ok(bytes) = codec::encode_server(&ServerMessage::Push(
                    PushUpdate::TorrentList(Box::new(list)),
                )) && bytes != last_list
                {
                    last_list = bytes.clone();
                    if !enqueue_outbound(&tx, &shutdown, WsMessage::Binary(bytes.into())) {
                        break;
                    }
                }
                let stats = proto::SessionStats::from(&api.api_session_stats());
                if let Ok(bytes) = codec::encode_server(&ServerMessage::Push(
                    PushUpdate::SessionStats(Box::new(stats)),
                )) && bytes != last_stats
                {
                    last_stats = bytes.clone();
                    if !enqueue_outbound(&tx, &shutdown, WsMessage::Binary(bytes.into())) {
                        break;
                    }
                }
                if let Some(snapshot) = &columns_snapshot {
                    let state = CustomColumnsState {
                        columns: snapshot.state.columns.clone(),
                        connected: snapshot.state.connected,
                        source: snapshot.state.source.clone(),
                    };
                    if let Ok(bytes) = codec::encode_server(&ServerMessage::Push(
                        PushUpdate::CustomColumns(Box::new(state)),
                    )) && bytes != last_columns
                    {
                        last_columns = bytes.clone();
                        if !enqueue_outbound(&tx, &shutdown, WsMessage::Binary(bytes.into())) {
                            break;
                        }
                    }
                }
            }
        }));
    }

    // Log forwarder: subscribes to the session-wide log broadcast and
    // forwards raw line bytes to connections that asked for them.
    if let Some(line_broadcast) = line_broadcast {
        let state = state.clone();
        let tx = tx.clone();
        let shutdown = shutdown.clone();
        let mut log_rx: broadcast::Receiver<bytes::Bytes> = line_broadcast.subscribe();
        background_tasks.push(tokio::spawn(async move {
            loop {
                match log_rx.recv().await {
                    Ok(bytes) => {
                        if state.lock().logs {
                            let frame = codec::encode_server(&ServerMessage::Push(
                                PushUpdate::LogLines(bytes.to_vec()),
                            ))
                            .unwrap_or_default();
                            if !enqueue_outbound(&tx, &shutdown, WsMessage::Binary(frame.into())) {
                                break;
                            }
                        }
                    }
                    Err(broadcast::error::RecvError::Lagged(n)) => {
                        if state.lock().logs {
                            let marker = format!("--- log stream lagged, {n} lines skipped ---\n")
                                .into_bytes();
                            let frame = codec::encode_server(&ServerMessage::Push(
                                PushUpdate::LogLines(marker),
                            ))
                            .unwrap_or_default();
                            if !enqueue_outbound(&tx, &shutdown, WsMessage::Binary(frame.into())) {
                                break;
                            }
                        }
                    }
                    Err(broadcast::error::RecvError::Closed) => break,
                }
            }
        }));
    }

    // Reader loop: decode client frames and dispatch, probing idle clients
    // with transport-level Pings so half-open connections don't linger.
    let mut heartbeat =
        tokio::time::interval(limits.heartbeat_interval.max(Duration::from_millis(1)));
    heartbeat.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    // Consume the immediate first tick: the first probe goes out one full
    // heartbeat interval after connect.
    heartbeat.tick().await;
    let mut last_seen = tokio::time::Instant::now();

    loop {
        let idle_deadline = tokio::time::sleep_until(last_seen + limits.client_idle_timeout);
        tokio::pin!(idle_deadline);
        let msg = tokio::select! {
            biased;
            next = ws_receiver.next() => match next {
                Some(Ok(msg)) => msg,
                Some(Err(e)) => {
                    tracing::debug!(error = %e, "websocket read failed");
                    break;
                }
                None => break,
            },
            _ = &mut idle_deadline => {
                tracing::debug!("websocket client idle timeout; disconnecting half-open client");
                break;
            }
            _ = heartbeat.tick() => {
                if !enqueue_outbound(&tx, &shutdown, WsMessage::Ping(Bytes::new())) {
                    break;
                }
                continue;
            }
            _ = shutdown_rx.changed() => break,
        };
        last_seen = tokio::time::Instant::now();

        let data = match msg {
            WsMessage::Binary(data) => data,
            WsMessage::Close(_) => break,
            // Transport Ping/Pong and text frames carry no protocol payload;
            // tungstenite automatically answers transport Pings.
            _ => continue,
        };
        let msg = match codec::decode_client(&data) {
            Ok(msg) => msg,
            Err(e) => {
                tracing::warn!(error = %e, "undecodable client frame");
                continue;
            }
        };
        match msg {
            ClientMessage::Request { id, req } => {
                let result = handle_request(
                    &api.get(),
                    req,
                    columns.as_deref(),
                    artwork.as_deref(),
                    settings.as_deref(),
                )
                .await;
                let frame = codec::encode_server(&ServerMessage::Response { id, result })
                    .unwrap_or_else(|e| {
                        codec::encode_server(&ServerMessage::Response {
                            id,
                            result: Err(proto::ProtoError::internal(format!(
                                "failed to encode response: {e}"
                            ))),
                        })
                        .expect("error frame encoding cannot fail")
                    });
                if !enqueue_outbound(&tx, &shutdown, WsMessage::Binary(frame.into())) {
                    break;
                }
            }
            ClientMessage::Subscribe { torrent } => match torrent {
                None => state.lock().session_level = true,
                Some(id) => {
                    state.lock().torrents.insert(id);
                }
            },
            ClientMessage::Unsubscribe { torrent } => match torrent {
                None => state.lock().session_level = false,
                Some(id) => {
                    state.lock().torrents.remove(&id);
                }
            },
            ClientMessage::SubscribeLogs(v) => state.lock().logs = v,
            ClientMessage::Ping => {
                let frame = codec::encode_server(&ServerMessage::Pong).unwrap_or_default();
                if !enqueue_outbound(&tx, &shutdown, WsMessage::Binary(frame.into())) {
                    break;
                }
            }
        }
    }

    // Dropping our sender and cancelling every cloned sender closes the
    // writer's queue. Join the tasks so no detached sampler/log forwarder can
    // retain the ApiSlot (and potentially a replaced session) after disconnect.
    shutdown.send_replace(true);
    drop(tx);
    for task in &background_tasks {
        task.abort();
    }
    for task in background_tasks {
        let _ = task.await;
    }
    let _ = writer.await;
}

/// The WS route plus the embedded web client, served on the daemon's own
/// port at `/` — the same port and path the classic React webui occupies
/// in the upstream `rqbit server`. `columns` (when present) provides
/// hook-declared custom columns: the sampler pushes their state and
/// list/details responses are decorated with their values. `artwork` (when
/// present) decorates list/details with resolved per-torrent artwork and
/// serves the artwork bytes route. `settings` (when present) answers the
/// session settings requests. `api` must be the same slot a settings
/// backend swaps, so rebuilds reach live connections.
pub fn router(
    api: ApiSlot,
    line_broadcast: Option<LineBroadcast>,
    columns: Option<Arc<ColumnsProvider>>,
    artwork: Option<Arc<ArtworkProvider>>,
    settings: Option<Arc<dyn SessionSettingsBackend>>,
) -> axum::Router {
    use axum::routing::get;

    axum::Router::new()
        .route("/ws", get(ws_route))
        .merge(crate::media::router())
        .fallback(serve_static)
        .with_state((api, line_broadcast, columns, settings, artwork))
}

/// Shared router state: the Api slot plus the optional services. Also the
/// state the media routes (`media.rs`) extract the Api slot from.
pub(crate) type RouterState = (
    ApiSlot,
    Option<LineBroadcast>,
    Option<Arc<ColumnsProvider>>,
    Option<Arc<dyn SessionSettingsBackend>>,
    Option<Arc<ArtworkProvider>>,
);

/// Serve the embedded web client under `/` (upstream-webui convention):
/// `/` (and `/index.html`) is the HTML, whose relative `./pkg/…` asset paths
/// resolve to `/pkg/…`. The same router is what the desktop app serves for
/// its own session (the bundled web view).
async fn serve_static(uri: axum::http::Uri) -> axum::response::Response {
    use axum::http::{StatusCode, header};
    use axum::response::IntoResponse;

    let path = uri.path();
    match path {
        "/" | "/index.html" => {
            let html = if crate::embed::APP_BUILT {
                crate::embed::INDEX_HTML
            } else {
                crate::embed::NOT_BUILT_HTML
            };
            return (
                [(header::CONTENT_TYPE, crate::embed::CONTENT_TYPE_HTML)],
                html,
            )
                .into_response();
        }
        _ => {}
    }
    if let Some(p) = path.strip_prefix("/pkg/") {
        let (body, content_type) = match p {
            "web_gpui.js" => (crate::embed::APP_JS, crate::embed::CONTENT_TYPE_JS),
            "web_gpui_bg.wasm" => (crate::embed::APP_WASM, crate::embed::CONTENT_TYPE_WASM),
            _ => return (StatusCode::NOT_FOUND, "not found\n").into_response(),
        };
        return ([(header::CONTENT_TYPE, content_type)], body).into_response();
    }
    (StatusCode::NOT_FOUND, "not found\n").into_response()
}

async fn ws_route(
    axum::extract::State((api, line_broadcast, columns, settings, artwork)): axum::extract::State<
        RouterState,
    >,
    upgrade: axum::extract::ws::WebSocketUpgrade,
) -> axum::response::Response {
    upgrade.on_upgrade(move |socket| {
        run_connection(socket, api, line_broadcast, columns, artwork, settings)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The outbound queue is strictly bounded: filling it to capacity is
    /// fine, and the next frame signals connection shutdown instead of
    /// growing the buffer or blocking a producer.
    #[tokio::test]
    async fn outbound_queue_full_triggers_shutdown() {
        let (tx, rx) = mpsc::channel::<WsMessage>(2);
        let (shutdown, shutdown_rx) = watch::channel(false);

        assert!(enqueue_outbound(
            &tx,
            &shutdown,
            WsMessage::Ping(Bytes::new())
        ));
        assert!(enqueue_outbound(
            &tx,
            &shutdown,
            WsMessage::Pong(Bytes::new())
        ));
        assert!(!shutdown_rx.has_changed().unwrap());

        assert!(!enqueue_outbound(
            &tx,
            &shutdown,
            WsMessage::Ping(Bytes::new())
        ));
        assert!(shutdown_rx.has_changed().unwrap());
        assert!(*shutdown_rx.borrow());

        // Once the connection is torn down, enqueueing is a clean no-op.
        drop(rx);
        let (tx, rx) = mpsc::channel::<WsMessage>(1);
        drop(rx);
        assert!(!enqueue_outbound(
            &tx,
            &shutdown,
            WsMessage::Ping(Bytes::new())
        ));
    }
}
