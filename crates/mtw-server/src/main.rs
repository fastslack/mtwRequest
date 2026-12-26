//! mtwRequest Server
//!
//! Production binary that runs the mtwRequest real-time framework.
//! Now with native data store (SQLite) and bridge support.
//!
//! Usage:
//!   mtw-server                     # loads mtw.toml from current dir
//!   mtw-server --config path.toml  # custom config path
//!   MTW_HOST=0.0.0.0 MTW_PORT=9090 mtw-server  # env overrides

mod access;
mod rust_services;
mod whatsapp;

/// mimalloc as the global allocator. The server's hot paths do many small
/// short-lived allocations (per-message encode/decode, per-connection bookkeeping);
/// mimalloc services those ~2–3× faster than the system allocator (measured,
/// load-robust) for no API change.
#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

use std::net::SocketAddr;
use std::sync::Arc;

use tokio::sync::Semaphore;

use mtw_core::MtwConfig;
use mtw_protocol::{MsgType, MtwMessage, Payload, TransportEvent};
use mtw_router::{ChannelManager, MiddlewareChain, MtwRouter};
use mtw_store::MtwStore;
use mtw_transport::ws::WebSocketTransport;
use mtw_transport::MtwTransport;

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "info,mtw=debug".into()),
        )
        .init();

    // Load config
    let (config, raw_toml) = load_config()?;

    // ── Outbound networking profile ─────────────────────────
    // Install the process-wide reqwest factory BEFORE constructing
    // any AI/exchange/integration provider — those pick up the
    // installed profile through `mtw_net::default_client_builder()`.
    // Missing `[net]` falls back to a stock direct client (same as
    // pre-0.4.0 behaviour).
    if let Some(raw) = raw_toml.as_deref() {
        match mtw_net::NetConfig::from_mtw_toml(raw) {
            Ok(net_cfg) => {
                let default_profile = net_cfg.default_profile.clone();
                let factory = mtw_net::NetFactory::new(net_cfg);
                if mtw_net::install(factory).is_ok() {
                    tracing::info!(
                        profile = %default_profile,
                        "outbound profile installed"
                    );
                } else {
                    tracing::warn!("net factory already installed — keeping prior");
                }
            }
            Err(e) => {
                tracing::warn!(error = %e, "could not parse [net] — falling back to direct egress");
            }
        }
    }

    let host = std::env::var("MTW_HOST").unwrap_or_else(|_| config.server.host.clone());
    let port: u16 = std::env::var("MTW_PORT")
        .ok()
        .and_then(|p| p.parse().ok())
        .unwrap_or(config.server.port);

    let ws_path = &config.transport.websocket.path;
    let ping_interval = config.transport.websocket.ping_interval;

    let addr: SocketAddr = format!("{}:{}", host, port).parse()?;

    // ── Data Store ──────────────────────────────────────────
    let store: Option<Arc<dyn MtwStore>> = if let Some(ref store_cfg) = config.store {
        let st = mtw_store::from_config(&mtw_store::StoreConfig {
            path: store_cfg.path.clone(),
            readonly: store_cfg.readonly,
            pool_size: store_cfg.pool_size,
            cache_mb: store_cfg.cache_mb,
            mmap_mb: store_cfg.mmap_mb,
            busy_timeout_ms: store_cfg.busy_timeout_ms,
        })?;
        let info = st.info().await?;
        tracing::info!(
            tables = %info["table_count"],
            size = %info["size_mb"],
            "store ready"
        );
        Some(Arc::from(st))
    } else {
        tracing::info!("no [store] configured — running without data store");
        None
    };

    // ── Bridge (optional — connects when external service is available) ──
    let bridge: Option<Arc<dyn mtw_bridge::MtwBridge>> =
        if let Some(bridge_cfg) = config.store.as_ref().and_then(|s| s.bridge.as_ref()) {
            match mtw_bridge::from_config(&mtw_bridge::BridgeConfig {
                socket: bridge_cfg.socket.clone(),
                address: bridge_cfg.address.clone(),
                timeout_ms: bridge_cfg.timeout_ms,
            })
            .await
            {
                Ok(br) => {
                    tracing::info!("bridge connected");
                    Some(Arc::from(br))
                }
                Err(e) => {
                    tracing::warn!("bridge not available (will work without it): {}", e);
                    None
                }
            }
        } else {
            None
        };

    // ── WebSocket Transport ─────────────────────────────────
    let mut transport = WebSocketTransport::new(ws_path, ping_interval)
        .with_max_connections(config.server.max_connections)
        .with_max_message_size(config.transport.websocket.max_message_bytes()?)
        .with_auth(broker_auth_from_env()?);
    let mut event_rx = transport
        .take_event_receiver()
        .expect("event receiver already taken");

    transport.listen(addr).await?;

    tracing::info!("mtwRequest server v{}", env!("CARGO_PKG_VERSION"));
    tracing::info!("listening on ws://{}{}", addr, ws_path);

    // ── Rust Bridge Server (for mtwKernel delegation) ──────
    let bridge_socket =
        std::env::var("RUST_BRIDGE_SOCKET").unwrap_or_else(|_| default_bridge_socket().to_string());

    let services = rust_services::RustServices::new();
    let bridge_server = mtw_bridge::server::BridgeServer::new(&bridge_socket);
    services.register_all(&bridge_server, bridge.clone());

    // ── Torrent module (optional, gated by `torrent` cargo feature) ──
    #[cfg(feature = "torrent")]
    let _torrent_service = init_torrent_module(&bridge_server).await;

    let _bridge_handle = bridge_server.start().await?;
    tracing::info!(
        socket = %bridge_socket,
        tools = bridge_server.tool_count(),
        "rust bridge server started"
    );

    // ── Channels & Router ───────────────────────────────────
    let mut channel_mgr = ChannelManager::new();
    let channel_rx = channel_mgr.take_message_receiver().unwrap();

    for ch_config in &config.channels {
        let max_members = ch_config.max_members;
        let history = ch_config.history.unwrap_or(0);
        let history_max_bytes = ch_config.history_max_bytes;
        channel_mgr.create_channel_with_history_bytes(
            &ch_config.name,
            ch_config.auth,
            max_members,
            history,
            history_max_bytes,
        );
        tracing::info!(
            channel = %ch_config.name,
            max_members = ?max_members,
            history = history,
            history_max_bytes = history_max_bytes,
            "channel created"
        );
    }

    let middleware = MiddlewareChain::new();
    let router = Arc::new(MtwRouter::new(channel_mgr, middleware));
    let transport = Arc::new(transport);

    // ── Direct delivery sink (no forwarder task) ───────────
    // `Channel::publish` pushes envelopes straight into each connection's
    // writer queue via this sink, eliminating the central forwarder hop.
    // The `channel_rx` receiver still exists for other callers; we just
    // don't drive it here.
    drop(channel_rx);
    router
        .channels()
        .set_direct_sink(transport.clone() as Arc<dyn mtw_protocol::EnvelopeSink>);

    // ── WhatsApp integration (optional) ─────────────────────
    let whatsapp_integration = if let Some(ref wa_cfg) = config.whatsapp {
        whatsapp::WhatsAppIntegration::start(wa_cfg, router.clone())
            .await
            .unwrap_or_else(|e| {
                tracing::warn!(error = %e, "whatsapp: init failed, continuing without it");
                None
            })
    } else {
        None
    };

    tracing::info!("ready — waiting for connections (Ctrl+C to stop)");

    // ── Main event loop ─────────────────────────────────────
    // Requests (store reads, kernel tool calls over the bridge) run in their
    // own tasks so a slow one does not hold up every other connection; the
    // semaphore caps how many run at once.
    let request_slots = Arc::new(Semaphore::new(max_inflight_requests()));
    let stdin_eof = stdin_shutdown();
    tokio::pin!(stdin_eof);
    loop {
        tokio::select! {
            Some(event) = event_rx.recv() => {
                handle_event(
                    event,
                    &transport,
                    &router,
                    &store,
                    &bridge,
                    &whatsapp_integration,
                    &request_slots,
                )
                .await;
            }
            _ = tokio::signal::ctrl_c() => {
                tracing::info!("shutdown signal received");
                transport.shutdown().await?;
                break;
            }
            _ = &mut stdin_eof => {
                tracing::info!("stdin closed — shutting down");
                transport.shutdown().await?;
                break;
            }
        }
    }

    tracing::info!("server stopped");
    Ok(())
}

/// Resolves when `r` reaches EOF (or fails). The kernel closes our stdin to
/// stop us — Windows has no SIGTERM.
async fn wait_eof<R: tokio::io::AsyncRead + Unpin>(mut r: R) {
    use tokio::io::AsyncReadExt;
    let mut buf = [0u8; 256];
    while let Ok(n) = r.read(&mut buf).await {
        if n == 0 {
            break;
        }
    }
}

/// Stdin EOF as a shutdown signal, only when the supervisor asked for it.
async fn stdin_shutdown() {
    if std::env::var("MTW_EXIT_ON_STDIN_EOF").as_deref() == Ok("1") {
        wait_eof(tokio::io::stdin()).await
    } else {
        std::future::pending::<()>().await
    }
}

/// Where the kernel tool bridge listens when RUST_BRIDGE_SOCKET is unset.
fn default_bridge_socket() -> &'static str {
    #[cfg(windows)]
    {
        r"\\.\pipe\mtw-rust"
    }
    #[cfg(not(windows))]
    {
        "/tmp/mtw-rust.sock"
    }
}

/// Build the WebSocket handshake authorizer from the environment.
///
/// - `MTW_AUTH_KERNEL_URL` (e.g. `http://kernel:3087`): every connection's
///   token is validated against the kernel's `GET /api/auth/broker`; only
///   the super-admin token passes. Kernel unreachable ⇒ rejected.
/// - `MTW_AUTH_CACHE_SECS` (default 10): how long a valid token is reused
///   without asking the kernel again (0 disables the cache).
/// - `MTW_AUTH_DISABLED=true`: explicit opt-out — accept every connection.
///   Only for isolated development setups.
///
/// With none of these set the broker rejects every connection (fail
/// closed): it exposes the database and every tool, so it must never be
/// open by accident.
fn broker_auth_from_env(
) -> Result<Arc<dyn mtw_transport::auth::MtwHandshakeAuth>, Box<dyn std::error::Error>> {
    use mtw_transport::auth::{DenyAll, KernelBrokerAuth, MtwHandshakeAuth};

    struct AllowAll;
    #[async_trait::async_trait]
    impl MtwHandshakeAuth for AllowAll {
        async fn authorize(&self, _token: Option<&str>) -> mtw_transport::auth::AuthDecision {
            mtw_transport::auth::AuthDecision::Allow
        }
    }

    let kernel_url = std::env::var("MTW_AUTH_KERNEL_URL")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let disabled = matches!(
        std::env::var("MTW_AUTH_DISABLED")
            .ok()
            .as_deref()
            .map(str::trim),
        Some("1") | Some("true") | Some("yes")
    );

    if let Some(url) = kernel_url {
        let ttl_secs: u64 = std::env::var("MTW_AUTH_CACHE_SECS")
            .ok()
            .and_then(|v| v.trim().parse().ok())
            .unwrap_or(10);
        let auth = KernelBrokerAuth::new(&url, std::time::Duration::from_secs(ttl_secs))?;
        tracing::info!(
            endpoint = %auth.endpoint(),
            cache_secs = ttl_secs,
            "broker auth: validating every WebSocket handshake against the kernel"
        );
        return Ok(Arc::new(auth));
    }
    if disabled {
        tracing::warn!(
            "broker auth DISABLED (MTW_AUTH_DISABLED) — anyone who reaches this port \
             can read the database and call every tool"
        );
        return Ok(Arc::new(AllowAll));
    }
    tracing::error!(
        "broker auth: MTW_AUTH_KERNEL_URL is not set — rejecting every WebSocket \
         connection. Set it (e.g. http://kernel:3087) or MTW_AUTH_DISABLED=true"
    );
    Ok(Arc::new(DenyAll))
}

/// Load config from file or create default. Also returns the raw TOML
/// content (when a file was found) so callers can parse extra sections
/// — e.g. mtw-net's `[net]` — without re-reading from disk.
fn load_config() -> Result<(MtwConfig, Option<String>), Box<dyn std::error::Error>> {
    let args: Vec<String> = std::env::args().collect();
    let config_path = if let Some(idx) = args.iter().position(|a| a == "--config") {
        args.get(idx + 1).map(|s| s.as_str())
    } else {
        None
    };

    if let Some(path) = config_path {
        tracing::info!(path = %path, "loading config");
        let raw = std::fs::read_to_string(path)?;
        return Ok((MtwConfig::from_str(&raw)?, Some(raw)));
    }

    for path in &["mtw.toml", "config/mtw.toml", "/etc/mtw/mtw.toml"] {
        if std::path::Path::new(path).exists() {
            tracing::info!(path = %path, "loading config");
            let raw = std::fs::read_to_string(path)?;
            return Ok((MtwConfig::from_str(&raw)?, Some(raw)));
        }
    }

    tracing::info!("no config file found, using defaults");
    Ok((MtwConfig::default_config(), None))
}

/// Handle a single transport event
/// Default cap on requests running at once; `MTW_MAX_INFLIGHT_REQUESTS`
/// overrides it. When every slot is taken the event loop waits for one,
/// which pushes back on clients instead of queueing without bound.
const DEFAULT_MAX_INFLIGHT_REQUESTS: usize = 256;

fn max_inflight_requests() -> usize {
    std::env::var("MTW_MAX_INFLIGHT_REQUESTS")
        .ok()
        .and_then(|v| v.parse::<usize>().ok())
        .filter(|&n| n > 0)
        .unwrap_or(DEFAULT_MAX_INFLIGHT_REQUESTS)
}

#[allow(clippy::too_many_arguments)]
async fn handle_event(
    event: TransportEvent,
    transport: &Arc<WebSocketTransport>,
    router: &Arc<MtwRouter>,
    store: &Option<Arc<dyn MtwStore>>,
    bridge: &Option<Arc<dyn mtw_bridge::MtwBridge>>,
    whatsapp: &Option<whatsapp::WhatsAppIntegration>,
    request_slots: &Arc<Semaphore>,
) {
    match event {
        TransportEvent::Connected(ref conn_id, ref meta) => {
            access::register(conn_id, meta);
            tracing::info!(
                conn_id = %conn_id,
                addr = ?meta.remote_addr,
                "client connected"
            );
        }

        TransportEvent::Disconnected(ref conn_id, ref reason) => {
            tracing::info!(conn_id = %conn_id, reason = ?reason, "client disconnected");
            router.channels().remove_connection(conn_id);
            access::forget(conn_id);
        }

        TransportEvent::Message(conn_id, msg) => {
            // Hold the sender to what its role allows, and stamp RPC
            // requests with who sent them (see access.rs).
            let msg_id = msg.id.clone();
            let msg = match access::admit(&access::role_of(&conn_id), &conn_id, msg) {
                Ok(m) => m,
                Err(access::Refusal(why)) => {
                    tracing::debug!(conn_id = %conn_id, why, "message refused");
                    let _ = transport
                        .send(&conn_id, MtwMessage::error(403, why).with_ref(&msg_id))
                        .await;
                    return;
                }
            };
            // Requests can wait on SQLite or on a kernel tool for seconds;
            // run them off the loop. Clients match responses by `ref_id`, so
            // their order does not matter. Everything else (subscribe,
            // publish, ping…) is quick and stays in order on the loop.
            if matches!(msg.msg_type, MsgType::Request) {
                let Ok(permit) = request_slots.clone().acquire_owned().await else {
                    return;
                };
                let transport = transport.clone();
                let router = router.clone();
                let store = store.clone();
                let bridge = bridge.clone();
                let whatsapp = whatsapp.clone();
                tokio::spawn(async move {
                    let _permit = permit;
                    dispatch_message(
                        &conn_id, &msg, &transport, &router, &store, &bridge, &whatsapp,
                    )
                    .await;
                });
            } else {
                dispatch_message(&conn_id, &msg, transport, router, store, bridge, whatsapp).await;
            }
        }

        TransportEvent::Binary(ref conn_id, ref data) => {
            tracing::debug!(conn_id = %conn_id, size = data.len(), "binary data received");
        }

        TransportEvent::Error(ref conn_id, ref error) => {
            tracing::error!(conn_id = %conn_id, error = %error, "transport error");
        }
    }
}

/// Handle one message and report a failure back to the client.
async fn dispatch_message(
    conn_id: &String,
    msg: &MtwMessage,
    transport: &Arc<WebSocketTransport>,
    router: &Arc<MtwRouter>,
    store: &Option<Arc<dyn MtwStore>>,
    bridge: &Option<Arc<dyn mtw_bridge::MtwBridge>>,
    whatsapp: &Option<whatsapp::WhatsAppIntegration>,
) {
    if let Err(e) = handle_message(conn_id, msg, transport, router, store, bridge, whatsapp).await {
        tracing::error!(conn_id = %conn_id, error = %e, "message handling error");
        let err_msg = MtwMessage::error(500, e.to_string());
        let _ = transport.send(conn_id, err_msg).await;
    }
}

/// Handle a single incoming message
async fn handle_message(
    conn_id: &String,
    msg: &MtwMessage,
    transport: &Arc<WebSocketTransport>,
    router: &Arc<MtwRouter>,
    store: &Option<Arc<dyn MtwStore>>,
    bridge: &Option<Arc<dyn mtw_bridge::MtwBridge>>,
    whatsapp: &Option<whatsapp::WhatsAppIntegration>,
) -> Result<(), mtw_core::MtwError> {
    match &msg.msg_type {
        MsgType::Subscribe => {
            if let Some(channel) = &msg.channel {
                router.channels().subscribe(channel, conn_id)?;
                let ack = MtwMessage::response(
                    &msg.id,
                    Payload::Json(serde_json::json!({
                        "subscribed": channel,
                        "members": router.channels()
                            .get(channel)
                            .map(|c| c.subscriber_count())
                            .unwrap_or(0),
                    })),
                );
                transport.send(conn_id, ack).await?;
                tracing::debug!(conn_id = %conn_id, channel = %channel, "subscribed");
            }
        }

        MsgType::Unsubscribe => {
            if let Some(channel) = &msg.channel {
                router.channels().unsubscribe(channel, conn_id);
                let ack = MtwMessage::response(
                    &msg.id,
                    Payload::Json(serde_json::json!({"unsubscribed": channel})),
                );
                transport.send(conn_id, ack).await?;
            }
        }

        MsgType::Publish => {
            if let Some(channel_name) = &msg.channel {
                if let Some(channel) = router.channels().get(channel_name) {
                    let count = channel.publish(msg.clone(), Some(conn_id)).await?;
                    let ack = MtwMessage::response(
                        &msg.id,
                        Payload::Json(serde_json::json!({
                            "published": channel_name,
                            "recipients": count,
                        })),
                    );
                    transport.send(conn_id, ack).await?;
                } else {
                    let err =
                        MtwMessage::error(404, format!("channel '{}' not found", channel_name));
                    transport.send(conn_id, err).await?;
                }
            }
        }

        // ── Store Query: read data directly from SQLite (fast path) ──
        MsgType::Request => {
            let response = handle_request(msg, store, bridge, whatsapp).await;
            transport.send(conn_id, response).await?;
        }

        MsgType::Connect => {
            // Client handshake — respond with ack containing conn_id
            let ack = MtwMessage::new(
                MsgType::Ack,
                Payload::Json(serde_json::json!({ "conn_id": conn_id })),
            )
            .with_ref(&msg.id);
            transport.send(conn_id, ack).await?;
            tracing::debug!(conn_id = %conn_id, "connect handshake completed");
        }

        MsgType::Ping => {
            let pong = MtwMessage::new(MsgType::Pong, Payload::None).with_ref(&msg.id);
            transport.send(conn_id, pong).await?;
        }

        MsgType::Disconnect => {
            tracing::debug!(conn_id = %conn_id, "client requested disconnect");
            transport.close(conn_id).await?;
        }

        // Response/Error: to the one connection that asked, when the kernel
        // names it (reply_to); otherwise back to the channel's subscribers
        // (RPC correlation via ref_id).
        MsgType::Response | MsgType::Error => {
            if let Some(target) = access::reply_target(&access::role_of(conn_id), msg) {
                if let Err(e) = transport.send(&target, msg.clone()).await {
                    tracing::debug!(target = %target, error = %e, "reply target gone");
                }
            } else if let Some(channel_name) = &msg.channel {
                if let Some(channel) = router.channels().get(channel_name) {
                    channel.publish(msg.clone(), Some(conn_id)).await?;
                }
            }
        }

        _ => {
            tracing::debug!(conn_id = %conn_id, msg_type = ?msg.msg_type, "unhandled message type");
        }
    }

    Ok(())
}

/// Handle a Request message — route to store (reads) or bridge (writes)
async fn handle_request(
    msg: &MtwMessage,
    store: &Option<Arc<dyn MtwStore>>,
    bridge: &Option<Arc<dyn mtw_bridge::MtwBridge>>,
    whatsapp: &Option<whatsapp::WhatsAppIntegration>,
) -> MtwMessage {
    // Extract action from metadata or payload
    let action = msg
        .metadata
        .get("action")
        .and_then(|v| v.as_str())
        .unwrap_or("");

    // ── Route: broker.info → what this broker can do ──
    if action == "broker.info" {
        return MtwMessage::response(
            &msg.id,
            Payload::Json(serde_json::json!({
                "version": env!("CARGO_PKG_VERSION"),
                "features": access::FEATURES,
            })),
        );
    }

    // ── Route: whatsapp.* → WhatsApp integration ──
    if action.starts_with("whatsapp.") {
        if let Some(wa) = whatsapp {
            return wa.handle_action(action, msg).await;
        }
        return MtwMessage::error(503, "whatsapp integration not active").with_ref(&msg.id);
    }

    let tool = msg
        .metadata
        .get("tool")
        .and_then(|v| v.as_str())
        .unwrap_or("");

    // ── Route: query (read) → Store (Rust, fast) ──
    if action == "query" || action == "query_raw" {
        if let Some(store) = store {
            let result = if action == "query_raw" {
                let sql = msg.payload.as_text().unwrap_or("");
                let params = msg
                    .metadata
                    .get("params")
                    .and_then(|v| v.as_array())
                    .cloned()
                    .unwrap_or_default();
                store.query_raw(sql, &params).await
            } else {
                let table = msg.payload.as_text().unwrap_or("");
                store.query(table, serde_json::json!({})).await
            };

            return match result {
                Ok(data) => MtwMessage::response(&msg.id, Payload::Json(data)),
                Err(e) => MtwMessage::error(500, e.to_string()).with_ref(&msg.id),
            };
        }
        return MtwMessage::error(503, "no store configured").with_ref(&msg.id);
    }

    // ── Route: store_info → Store metadata ──
    if action == "store_info" {
        if let Some(store) = store {
            return match store.info().await {
                Ok(info) => MtwMessage::response(&msg.id, Payload::Json(info)),
                Err(e) => MtwMessage::error(500, e.to_string()).with_ref(&msg.id),
            };
        }
        return MtwMessage::error(503, "no store configured").with_ref(&msg.id);
    }

    // ── Route: tool call → Bridge (external service) ──
    if !tool.is_empty() {
        if let Some(bridge) = bridge {
            let args = match &msg.payload {
                Payload::Json(v) => v.clone(),
                Payload::Text(t) => serde_json::json!({"input": t}),
                _ => serde_json::json!({}),
            };

            return match bridge.call_tool(tool, args).await {
                Ok(result) => MtwMessage::response(&msg.id, Payload::Json(result)),
                Err(e) => MtwMessage::error(500, e.to_string()).with_ref(&msg.id),
            };
        }
        return MtwMessage::error(503, "no bridge configured").with_ref(&msg.id);
    }

    // ── Fallback: echo ──
    MtwMessage::response(&msg.id, msg.payload.clone())
}

/// Initialise the torrent module on top of the existing bridge server.
///
/// Reads `[torrent]` from `mtw.toml` if present (loaded into a partial
/// `serde_json::Value`-shaped struct elsewhere); otherwise uses the
/// crate's defaults (clear-only profile, default storage path,
/// `127.0.0.1:9999` data plane).
///
/// Failures are logged and absorbed — the rest of the server still
/// starts, the kernel-side capability detection (`torrent.health`) just
/// returns nothing and the kernel falls back to the legacy path.
#[cfg(feature = "torrent")]
async fn init_torrent_module(
    bridge: &mtw_bridge::server::BridgeServer,
) -> Option<mtw_torrent::TorrentService> {
    let mut cfg = mtw_torrent::TorrentConfig::default();
    if let Ok(path) = std::env::var("TORRENT_STORAGE_PATH") {
        cfg.storage_path = Some(std::path::PathBuf::from(path));
    }
    if let Ok(listen) = std::env::var("TORRENT_HTTP_LISTEN") {
        cfg.http_listen = listen;
    }
    if let Ok(profile) = std::env::var("TORRENT_DEFAULT_PROFILE") {
        cfg.default_profile = profile;
    }
    if let Ok(quota) = std::env::var("TORRENT_STORAGE_QUOTA_BYTES") {
        if let Ok(n) = quota.parse() {
            cfg.storage_quota_bytes = Some(n);
        }
    }
    if let Ok(file) = std::env::var("TORRENT_PROFILES_FILE") {
        cfg.profiles_file = Some(std::path::PathBuf::from(file));
    }
    if std::env::var("TORRENT_ENABLED").as_deref() == Ok("false") {
        cfg.enabled = false;
    }

    match mtw_torrent::init(cfg, bridge).await {
        Ok(svc) => {
            tracing::info!("torrent module ready");
            Some(svc)
        }
        Err(e) => {
            tracing::warn!(error = %e, "torrent module init failed — kernel will fall back to legacy");
            None
        }
    }
}

#[cfg(test)]
mod stdin_eof_tests {
    use super::wait_eof;
    use tokio::io::AsyncWriteExt;

    #[tokio::test]
    async fn returns_once_the_writer_closes() {
        let (mut w, r) = tokio::io::duplex(64);
        let waiter = tokio::spawn(wait_eof(r));
        w.write_all(b"noise").await.unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(30)).await;
        assert!(!waiter.is_finished(), "returned before EOF");
        drop(w);
        tokio::time::timeout(std::time::Duration::from_secs(2), waiter)
            .await
            .unwrap()
            .unwrap();
    }
}
