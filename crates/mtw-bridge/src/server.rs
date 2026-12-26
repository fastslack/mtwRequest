//! Bridge server — listens on a local socket or named pipe and handles incoming tool requests.
//!
//! This is the reverse direction of `UnixBridge`: instead of Rust calling out to
//! an external process, the external process (e.g., mtwKernel in TypeScript)
//! calls into Rust-hosted tool handlers.
//!
//! # Example
//!
//! ```rust,no_run
//! use mtw_bridge::server::{BridgeServer, BridgeToolHandler};
//! use std::sync::Arc;
//!
//! # async fn example() {
//! let server = BridgeServer::new("/tmp/mtw-bridge.sock");
//!
//! // Register a simple tool
//! server.register_tool("echo", Arc::new(|args| {
//!     Box::pin(async move { Ok(args) })
//! }));
//!
//! // Register a compute-heavy tool
//! server.register_tool("compute.fibonacci", Arc::new(|args| {
//!     Box::pin(async move {
//!         let n = args["n"].as_u64().unwrap_or(10);
//!         let result = fib(n);
//!         Ok(serde_json::json!({ "result": result }))
//!     })
//! }));
//!
//! let handle = server.start().await.expect("failed to start bridge server");
//! // ... server is now accepting connections
//! server.shutdown();
//! handle.await.ok();
//! # }
//! # fn fib(n: u64) -> u64 { if n <= 1 { n } else { fib(n-1) + fib(n-2) } }
//! ```

use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::task::Poll;

use dashmap::DashMap;
use mtw_core::MtwError;
use mtw_ipc::{IpcListener, IpcStream};
use serde_json::Value;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::Semaphore;

use crate::events::BridgeEventBus;
use crate::protocol::{read_frame_length, BridgeEventFrame, BridgeRequest, BridgeResponse};

/// Handler function for a bridge tool.
///
/// Receives tool arguments as a JSON `Value` and returns a JSON `Value` result
/// or an `MtwError`.
pub type BridgeToolHandler = Arc<
    dyn Fn(Value) -> Pin<Box<dyn Future<Output = Result<Value, MtwError>> + Send>> + Send + Sync,
>;

/// Bridge server that listens on a local socket or named pipe and dispatches
/// incoming tool requests to registered handlers.
///
/// Each accepted connection is handled in its own tokio task, supporting
/// persistent (keep-alive) connections. Calls on one connection run side by
/// side, each answered under its own id as it ends; see [`MAX_IN_FLIGHT`].
pub struct BridgeServer {
    socket_path: String,
    tools: Arc<DashMap<String, BridgeToolHandler>>,
    shutdown: Arc<AtomicBool>,
    events: BridgeEventBus,
}

impl BridgeServer {
    /// Create a new bridge server bound to the given local socket path or
    /// named pipe endpoint.
    ///
    /// The socket file will be created (or replaced) when [`start`](Self::start) is called.
    pub fn new(socket_path: impl Into<String>) -> Self {
        Self {
            socket_path: socket_path.into(),
            tools: Arc::new(DashMap::new()),
            shutdown: Arc::new(AtomicBool::new(false)),
            events: BridgeEventBus::default(),
        }
    }

    /// Register a tool handler under the given name.
    ///
    /// If a tool with the same name already exists, it is replaced.
    pub fn register_tool(&self, name: impl Into<String>, handler: BridgeToolHandler) {
        self.tools.insert(name.into(), handler);
    }

    /// Number of registered tools.
    pub fn tool_count(&self) -> usize {
        self.tools.len()
    }

    /// Returns the event bus. Tool handlers (or any module holding a
    /// reference to the server) clone this and call `emit(topic, data)`
    /// to push frames to every connected client.
    pub fn event_bus(&self) -> BridgeEventBus {
        self.events.clone()
    }

    /// Start listening for connections.
    ///
    /// Returns a `JoinHandle` for the accept loop. The server runs until
    /// [`shutdown`](Self::shutdown) is called or the handle is aborted.
    pub async fn start(&self) -> Result<tokio::task::JoinHandle<()>, MtwError> {
        let mut listener = IpcListener::bind(&self.socket_path).map_err(|e| {
            MtwError::Transport(format!("bridge server bind '{}': {}", self.socket_path, e))
        })?;

        // Make the socket reachable from non-root callers (e.g. the
        // mtwKernel container running as uid 1000). Override via
        // `MTW_BRIDGE_SOCKET_MODE=0600` for hardened deployments where
        // both ends share a uid. Failure here is logged but not fatal —
        // the bridge still works for the user that owns the socket.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::env::var("MTW_BRIDGE_SOCKET_MODE")
                .ok()
                .and_then(|v| {
                    u32::from_str_radix(v.trim_start_matches("0o").trim_start_matches('0'), 8).ok()
                })
                .unwrap_or(0o666);
            if let Err(e) =
                std::fs::set_permissions(&self.socket_path, std::fs::Permissions::from_mode(mode))
            {
                tracing::warn!(
                    error = %e,
                    path = %self.socket_path,
                    "bridge server: chmod socket failed (continuing — non-root clients may fail to connect)"
                );
            } else {
                tracing::debug!(
                    path = %self.socket_path,
                    mode = format!("{:o}", mode),
                    "bridge server: socket mode set"
                );
            }
        }

        tracing::info!(path = %self.socket_path, tools = self.tools.len(), "bridge server listening");

        let tools = Arc::clone(&self.tools);
        let shutdown = Arc::clone(&self.shutdown);
        let socket_path = self.socket_path.clone();
        let events = self.events.clone();

        let handle = tokio::spawn(async move {
            loop {
                if shutdown.load(Ordering::Relaxed) {
                    break;
                }

                // Use a short timeout so we can check the shutdown flag periodically
                let accept_result = tokio::select! {
                    result = listener.accept() => Some(result),
                    _ = tokio::time::sleep(std::time::Duration::from_millis(100)) => {
                        continue;
                    }
                };

                match accept_result {
                    Some(Ok(stream)) => {
                        tracing::debug!("bridge server: new connection");
                        let tools = Arc::clone(&tools);
                        let events = events.clone();
                        tokio::spawn(handle_connection(stream, tools, events));
                    }
                    Some(Err(e)) => {
                        if shutdown.load(Ordering::Relaxed) {
                            break;
                        }
                        tracing::error!(error = %e, "bridge server accept error");
                        // Never spin at full CPU on a listener that keeps failing.
                        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                    }
                    None => continue,
                }
            }

            // Clean up the socket file — not applicable to a named pipe,
            // which has no filesystem entry to remove.
            if !mtw_ipc::is_pipe(&socket_path) {
                let _ = std::fs::remove_file(&socket_path);
            }
            tracing::info!("bridge server stopped");
        });

        Ok(handle)
    }

    /// Signal the server to stop accepting new connections.
    ///
    /// In-flight requests on existing connections will finish, but no new
    /// connections will be accepted.
    pub fn shutdown(&self) {
        self.shutdown.store(true, Ordering::Relaxed);
        tracing::info!("bridge server shutdown signaled");
    }

    /// Returns the socket path this server is bound to.
    pub fn socket_path(&self) -> &str {
        &self.socket_path
    }
}

/// Calls one connection may have running at once. Past it the server stops
/// reading that connection until one of them ends.
const MAX_IN_FLIGHT: usize = 256;

/// Outbound frame multiplexed onto a single connection's writer task —
/// either a response to a request or a server-pushed event.
enum OutFrame {
    Response(BridgeResponse),
    Event(BridgeEventFrame),
}

impl OutFrame {
    fn encode(&self) -> Result<Vec<u8>, rmp_serde::encode::Error> {
        let payload = match self {
            OutFrame::Response(r) => rmp_serde::to_vec_named(r)?,
            OutFrame::Event(e) => rmp_serde::to_vec_named(e)?,
        };
        let len = (payload.len() as u32).to_be_bytes();
        let mut frame = Vec::with_capacity(4 + payload.len());
        frame.extend_from_slice(&len);
        frame.extend_from_slice(&payload);
        Ok(frame)
    }
}

/// Handle a single persistent connection.
///
/// The connection is split in half:
/// - the **reader** task reads requests, dispatches handlers, and pushes
///   responses through an internal mpsc;
/// - the **writer** task owns the write half and serializes both
///   responses and broadcast events into the socket;
/// - the **event pump** subscribes to the shared `BridgeEventBus` and
///   forwards every event into the writer's mpsc.
///
/// Splitting writes through a single mpsc avoids interleaving response
/// bytes with event bytes mid-frame.
async fn handle_connection(
    stream: IpcStream,
    tools: Arc<DashMap<String, BridgeToolHandler>>,
    events: BridgeEventBus,
) {
    let (mut reader, mut writer) = tokio::io::split(stream);

    let (out_tx, mut out_rx) = tokio::sync::mpsc::unbounded_channel::<OutFrame>();

    // Writer task — single point of socket writes.
    let writer_task = tokio::spawn(async move {
        while let Some(frame) = out_rx.recv().await {
            let bytes = match frame.encode() {
                Ok(b) => b,
                Err(e) => {
                    tracing::error!(error = %e, "bridge server: encode out-frame");
                    continue;
                }
            };
            if let Err(e) = writer.write_all(&bytes).await {
                tracing::debug!(error = %e, "bridge server: write failed, closing writer");
                break;
            }
            if let Err(e) = writer.flush().await {
                tracing::debug!(error = %e, "bridge server: flush failed, closing writer");
                break;
            }
        }
    });

    // Event pump — broadcasts events into this connection's writer.
    let pump_tx = out_tx.clone();
    let mut event_rx = events.subscribe();
    let pump_task = tokio::spawn(async move {
        loop {
            match event_rx.recv().await {
                Ok(frame) => {
                    if pump_tx.send(OutFrame::Event(frame)).is_err() {
                        // Writer is gone; connection is closing.
                        break;
                    }
                }
                Err(tokio::sync::broadcast::error::RecvError::Lagged(n)) => {
                    tracing::warn!(
                        skipped = n,
                        "bridge server: event subscriber lagged, skipping frames"
                    );
                    continue;
                }
                Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
            }
        }
    });

    let in_flight = Arc::new(Semaphore::new(MAX_IN_FLIGHT));

    // Reader loop — request → response.
    loop {
        let mut len_buf = [0u8; 4];
        match reader.read_exact(&mut len_buf).await {
            Ok(_) => {}
            Err(e) => {
                if e.kind() == std::io::ErrorKind::UnexpectedEof {
                    tracing::debug!("bridge server: client disconnected");
                } else {
                    tracing::debug!(error = %e, "bridge server: read error, closing connection");
                }
                break;
            }
        }

        let payload_len = read_frame_length(&len_buf);
        if payload_len > 10 * 1024 * 1024 {
            tracing::error!(
                len = payload_len,
                "bridge server: request too large, closing connection"
            );
            let _ = out_tx.send(OutFrame::Response(BridgeResponse {
                id: "unknown".into(),
                result: None,
                error: Some("request too large".into()),
            }));
            break;
        }

        let mut payload = vec![0u8; payload_len];
        if let Err(e) = reader.read_exact(&mut payload).await {
            tracing::error!(error = %e, "bridge server: failed to read payload");
            break;
        }

        let request = match rmp_serde::from_slice::<BridgeRequest>(&payload) {
            Ok(req) => req,
            Err(e) => {
                tracing::error!(error = %e, "bridge server: failed to decode request");
                let _ = out_tx.send(OutFrame::Response(BridgeResponse {
                    id: "unknown".into(),
                    result: None,
                    error: Some(format!("decode error: {}", e)),
                }));
                continue;
            }
        };

        let req_id = request.id.clone();
        let tool_name = request.tool.clone();

        let handler = tools.get(&tool_name).map(|h| h.value().clone());
        let Some(handler) = handler else {
            let error = Err(format!("tool not found: {}", tool_name));
            if out_tx.send(respond(req_id, error)).is_err() {
                break;
            }
            continue;
        };

        let Ok(permit) = Arc::clone(&in_flight).acquire_owned().await else {
            break;
        };

        // Run the call here until it first has to wait. One that answers
        // right away keeps its place in line (a position added is there for
        // the check sent after it); one that waits, such as an LLM call,
        // moves to its own task so it does not hold up the rest.
        let mut call = handler(request.args);
        let first = std::future::poll_fn(|cx| Poll::Ready(call.as_mut().poll(cx))).await;
        if let Poll::Ready(result) = first {
            let result = result.map_err(|e| e.to_string());
            if out_tx.send(respond(req_id, result)).is_err() {
                tracing::debug!("bridge server: writer closed, ending reader");
                break;
            }
            continue;
        }

        let reply = out_tx.clone();
        tokio::spawn(async move {
            // Its own task, so a panic comes back as an error to answer with.
            let result = match tokio::spawn(call).await {
                Ok(result) => result.map_err(|e| e.to_string()),
                Err(e) => {
                    tracing::error!(error = %e, tool = %tool_name, "bridge server: tool failed");
                    Err(format!("tool failed: {}", tool_name))
                }
            };
            drop(permit);
            let _ = reply.send(respond(req_id, result));
        });
    }

    // The pump holds a sender too: stop it first, or the writer never ends.
    // Calls still running finish, and the writer goes with the last of them.
    pump_task.abort();
    let _ = pump_task.await;
    drop(out_tx);
    let _ = writer_task.await;
}

/// The frame that answers call `id`.
fn respond(id: String, result: Result<Value, String>) -> OutFrame {
    let (result, error) = match result {
        Ok(value) => (Some(value), None),
        Err(message) => (None, Some(message)),
    };
    OutFrame::Response(BridgeResponse { id, result, error })
}

#[cfg(test)]
mod tests {
    use super::*;
    use mtw_ipc::IpcStream;

    /// A fresh local-socket (or named-pipe) endpoint for a test, backed by a
    /// tempdir that must outlive the test (the socket file lives inside it
    /// on Unix; ignored by `unique_test_endpoint` on Windows).
    fn temp_socket() -> (tempfile::TempDir, String) {
        let dir = tempfile::tempdir().unwrap();
        let endpoint = mtw_ipc::unique_test_endpoint(dir.path(), "bridge");
        (dir, endpoint)
    }

    /// Helper: send a BridgeRequest over a stream and read the BridgeResponse
    async fn send_request(stream: &mut IpcStream, req: &BridgeRequest) -> BridgeResponse {
        let frame = req.encode().unwrap();
        stream.write_all(&frame).await.unwrap();

        let mut len_buf = [0u8; 4];
        stream.read_exact(&mut len_buf).await.unwrap();
        let payload_len = read_frame_length(&len_buf);

        let mut payload = vec![0u8; payload_len];
        stream.read_exact(&mut payload).await.unwrap();

        BridgeResponse::decode(&payload).unwrap()
    }

    #[tokio::test]
    async fn test_register_tool_and_process_request() {
        let (_dir, socket_path) = temp_socket();
        let server = BridgeServer::new(&socket_path);

        server.register_tool("echo", Arc::new(|args| Box::pin(async move { Ok(args) })));
        assert_eq!(server.tool_count(), 1);

        let handle = server.start().await.unwrap();

        // Give the server a moment to bind
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;

        // Connect as a client
        let mut client = mtw_ipc::connect(&socket_path).await.unwrap();

        let req = BridgeRequest::new("echo", serde_json::json!({"hello": "world"}));
        let resp = send_request(&mut client, &req).await;

        assert_eq!(resp.id, req.id);
        assert!(!resp.is_error());
        assert_eq!(resp.result.unwrap()["hello"], "world");

        server.shutdown();
        let _ = tokio::time::timeout(std::time::Duration::from_secs(1), handle).await;
        drop(_dir);
    }

    #[tokio::test]
    async fn test_unknown_tool_returns_error() {
        let (_dir, socket_path) = temp_socket();
        let server = BridgeServer::new(&socket_path);

        let handle = server.start().await.unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;

        let mut client = mtw_ipc::connect(&socket_path).await.unwrap();

        let req = BridgeRequest::new("nonexistent.tool", serde_json::json!({}));
        let resp = send_request(&mut client, &req).await;

        assert_eq!(resp.id, req.id);
        assert!(resp.is_error());
        assert!(resp.error.unwrap().contains("tool not found"));

        server.shutdown();
        let _ = tokio::time::timeout(std::time::Duration::from_secs(1), handle).await;
        drop(_dir);
    }

    #[tokio::test]
    async fn test_multiple_tools_registered() {
        let (_dir, socket_path) = temp_socket();
        let server = BridgeServer::new(&socket_path);

        server.register_tool(
            "add",
            Arc::new(|args| {
                Box::pin(async move {
                    let a = args["a"].as_f64().unwrap_or(0.0);
                    let b = args["b"].as_f64().unwrap_or(0.0);
                    Ok(serde_json::json!({ "sum": a + b }))
                })
            }),
        );

        server.register_tool(
            "multiply",
            Arc::new(|args| {
                Box::pin(async move {
                    let a = args["a"].as_f64().unwrap_or(0.0);
                    let b = args["b"].as_f64().unwrap_or(0.0);
                    Ok(serde_json::json!({ "product": a * b }))
                })
            }),
        );

        server.register_tool(
            "greet",
            Arc::new(|args| {
                Box::pin(async move {
                    let name = args["name"].as_str().unwrap_or("world");
                    Ok(serde_json::json!({ "message": format!("Hello, {}!", name) }))
                })
            }),
        );

        assert_eq!(server.tool_count(), 3);

        let handle = server.start().await.unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;

        let mut client = mtw_ipc::connect(&socket_path).await.unwrap();

        // Test add
        let req = BridgeRequest::new("add", serde_json::json!({"a": 3, "b": 7}));
        let resp = send_request(&mut client, &req).await;
        assert!(!resp.is_error());
        assert_eq!(resp.result.unwrap()["sum"], 10.0);

        // Test multiply
        let req = BridgeRequest::new("multiply", serde_json::json!({"a": 4, "b": 5}));
        let resp = send_request(&mut client, &req).await;
        assert!(!resp.is_error());
        assert_eq!(resp.result.unwrap()["product"], 20.0);

        // Test greet
        let req = BridgeRequest::new("greet", serde_json::json!({"name": "Rust"}));
        let resp = send_request(&mut client, &req).await;
        assert!(!resp.is_error());
        assert_eq!(resp.result.unwrap()["message"], "Hello, Rust!");

        server.shutdown();
        let _ = tokio::time::timeout(std::time::Duration::from_secs(1), handle).await;
        drop(_dir);
    }

    #[tokio::test]
    async fn test_tool_handler_error_returns_error_response() {
        let (_dir, socket_path) = temp_socket();
        let server = BridgeServer::new(&socket_path);

        server.register_tool(
            "failing",
            Arc::new(|_args| {
                Box::pin(async move { Err(MtwError::Internal("something went wrong".into())) })
            }),
        );

        let handle = server.start().await.unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;

        let mut client = mtw_ipc::connect(&socket_path).await.unwrap();

        let req = BridgeRequest::new("failing", serde_json::json!({}));
        let resp = send_request(&mut client, &req).await;

        assert!(resp.is_error());
        assert!(resp.error.unwrap().contains("something went wrong"));

        server.shutdown();
        let _ = tokio::time::timeout(std::time::Duration::from_secs(1), handle).await;
        drop(_dir);
    }

    #[tokio::test]
    async fn test_event_bus_pushes_to_connected_client() {
        let (_dir, socket_path) = temp_socket();
        let server = BridgeServer::new(&socket_path);

        // A handler that emits an event partway through its execution.
        let bus = server.event_bus();
        server.register_tool(
            "trigger",
            Arc::new(move |_args| {
                let bus = bus.clone();
                Box::pin(async move {
                    bus.emit(
                        "torrent.progress",
                        serde_json::json!({"infohash": "abc", "progress": 0.42}),
                    );
                    Ok(serde_json::json!({"ok": true}))
                })
            }),
        );

        let handle = server.start().await.unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;

        let mut client = mtw_ipc::connect(&socket_path).await.unwrap();

        // Send the request that triggers the event.
        let req = BridgeRequest::new("trigger", serde_json::json!({}));
        let frame = req.encode().unwrap();
        client.write_all(&frame).await.unwrap();

        // We expect to read TWO frames now: one event, one response.
        // Order is technically race-y (the writer task pulls from a single
        // mpsc that both response and event push into), but since the
        // handler emits the event before returning Ok, the event arrives
        // first in practice. Decode both and identify by `type` field.
        let mut got_event = false;
        let mut got_response = false;
        for _ in 0..2 {
            let mut len_buf = [0u8; 4];
            tokio::time::timeout(
                std::time::Duration::from_secs(2),
                client.read_exact(&mut len_buf),
            )
            .await
            .expect("timeout reading frame")
            .unwrap();
            let payload_len = read_frame_length(&len_buf);
            let mut payload = vec![0u8; payload_len];
            client.read_exact(&mut payload).await.unwrap();

            let v: serde_json::Value = rmp_serde::from_slice(&payload).unwrap();
            if v.get("type").and_then(|t| t.as_str()) == Some("event") {
                assert_eq!(v["topic"], "torrent.progress");
                assert_eq!(v["data"]["infohash"], "abc");
                got_event = true;
            } else if v.get("id").is_some() {
                assert_eq!(v["result"]["ok"], true);
                got_response = true;
            } else {
                panic!("unexpected frame: {}", v);
            }
        }
        assert!(got_event, "did not receive event frame");
        assert!(got_response, "did not receive response frame");

        server.shutdown();
        let _ = tokio::time::timeout(std::time::Duration::from_secs(1), handle).await;
        drop(_dir);
    }

    #[tokio::test]
    async fn test_persistent_connection_multiple_requests() {
        let (_dir, socket_path) = temp_socket();
        let server = BridgeServer::new(&socket_path);

        server.register_tool(
            "counter",
            Arc::new(|args| {
                Box::pin(async move {
                    let n = args["n"].as_u64().unwrap_or(0);
                    Ok(serde_json::json!({ "n_plus_one": n + 1 }))
                })
            }),
        );

        let handle = server.start().await.unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;

        let mut client = mtw_ipc::connect(&socket_path).await.unwrap();

        // Send multiple requests on the same connection
        for i in 0..5u64 {
            let req = BridgeRequest::new("counter", serde_json::json!({"n": i}));
            let resp = send_request(&mut client, &req).await;
            assert!(!resp.is_error());
            assert_eq!(resp.result.unwrap()["n_plus_one"], i + 1);
        }

        server.shutdown();
        let _ = tokio::time::timeout(std::time::Duration::from_secs(1), handle).await;
        drop(_dir);
    }

    async fn write_request(stream: &mut IpcStream, req: &BridgeRequest) {
        stream.write_all(&req.encode().unwrap()).await.unwrap();
    }

    async fn read_response(stream: &mut IpcStream) -> BridgeResponse {
        let read = async {
            let mut len_buf = [0u8; 4];
            stream.read_exact(&mut len_buf).await.unwrap();
            let mut payload = vec![0u8; read_frame_length(&len_buf)];
            stream.read_exact(&mut payload).await.unwrap();
            rmp_serde::from_slice(&payload).unwrap()
        };
        tokio::time::timeout(std::time::Duration::from_secs(5), read)
            .await
            .expect("timeout reading a response")
    }

    /// A slow call must not hold up the ones sent after it on the socket.
    #[tokio::test]
    async fn slow_calls_run_side_by_side() {
        let (_dir, socket_path) = temp_socket();
        let server = BridgeServer::new(&socket_path);
        // Eight callers have to be inside at once for any of them to leave.
        let barrier = Arc::new(tokio::sync::Barrier::new(8));
        server.register_tool(
            "meet",
            Arc::new(move |args| {
                let barrier = barrier.clone();
                Box::pin(async move {
                    barrier.wait().await;
                    Ok(args)
                })
            }),
        );
        server.register_tool("quick", Arc::new(|args| Box::pin(async move { Ok(args) })));
        let _handle = server.start().await.unwrap();
        let mut client = mtw_ipc::connect(&socket_path).await.unwrap();

        let mut waiting = std::collections::HashMap::new();
        for i in 0..7u64 {
            let req = BridgeRequest::new("meet", serde_json::json!({ "i": i }));
            waiting.insert(req.id.clone(), i);
            write_request(&mut client, &req).await;
        }
        let quick = BridgeRequest::new("quick", serde_json::json!({}));
        write_request(&mut client, &quick).await;
        assert_eq!(read_response(&mut client).await.id, quick.id);

        let last = BridgeRequest::new("meet", serde_json::json!({ "i": 7 }));
        waiting.insert(last.id.clone(), 7);
        write_request(&mut client, &last).await;
        for _ in 0..8 {
            let resp = read_response(&mut client).await;
            let i = waiting.remove(&resp.id).expect("one answer per call");
            assert_eq!(resp.result.unwrap()["i"], i);
        }
    }

    /// Tools that answer without waiting still run in the order they came.
    #[tokio::test]
    async fn immediate_calls_keep_their_order() {
        let (_dir, socket_path) = temp_socket();
        let server = BridgeServer::new(&socket_path);
        let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        let log = seen.clone();
        server.register_tool(
            "note",
            Arc::new(move |args| {
                let log = log.clone();
                Box::pin(async move {
                    log.lock().unwrap().push(args["i"].as_u64().unwrap());
                    Ok(args)
                })
            }),
        );
        let _handle = server.start().await.unwrap();
        let mut client = mtw_ipc::connect(&socket_path).await.unwrap();
        for i in 0..200u64 {
            let req = BridgeRequest::new("note", serde_json::json!({ "i": i }));
            write_request(&mut client, &req).await;
        }
        for i in 0..200u64 {
            assert_eq!(read_response(&mut client).await.result.unwrap()["i"], i);
        }
        assert_eq!(*seen.lock().unwrap(), (0..200).collect::<Vec<u64>>());
    }

    /// No more than `MAX_IN_FLIGHT` calls of one connection run at a time,
    /// and the ones over the limit are answered, not dropped.
    #[tokio::test]
    async fn calls_in_flight_are_capped() {
        use std::sync::atomic::AtomicUsize;
        let (_dir, socket_path) = temp_socket();
        let server = BridgeServer::new(&socket_path);
        let (now, most) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
        let (n, m) = (now.clone(), most.clone());
        server.register_tool(
            "slow",
            Arc::new(move |args| {
                let (n, m) = (n.clone(), m.clone());
                Box::pin(async move {
                    m.fetch_max(n.fetch_add(1, Ordering::SeqCst) + 1, Ordering::SeqCst);
                    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
                    n.fetch_sub(1, Ordering::SeqCst);
                    Ok(args)
                })
            }),
        );
        let _handle = server.start().await.unwrap();
        let mut client = mtw_ipc::connect(&socket_path).await.unwrap();
        let total = MAX_IN_FLIGHT + 50;
        for _ in 0..total {
            write_request(&mut client, &BridgeRequest::new("slow", Value::Null)).await;
        }
        for _ in 0..total {
            assert!(!read_response(&mut client).await.is_error());
        }
        assert_eq!(most.load(Ordering::SeqCst), MAX_IN_FLIGHT);
    }

    /// A tool that panics fails its own call and nothing else.
    #[tokio::test]
    async fn a_panicking_call_gets_an_error() {
        let (_dir, socket_path) = temp_socket();
        let server = BridgeServer::new(&socket_path);
        server.register_tool(
            "boom",
            Arc::new(|_| {
                Box::pin(async move {
                    tokio::time::sleep(std::time::Duration::from_millis(5)).await;
                    panic!("on purpose")
                })
            }),
        );
        server.register_tool("quick", Arc::new(|args| Box::pin(async move { Ok(args) })));
        let _handle = server.start().await.unwrap();
        let mut client = mtw_ipc::connect(&socket_path).await.unwrap();
        write_request(&mut client, &BridgeRequest::new("boom", Value::Null)).await;
        assert!(read_response(&mut client).await.is_error());
        let quick = BridgeRequest::new("quick", serde_json::json!({}));
        write_request(&mut client, &quick).await;
        assert_eq!(read_response(&mut client).await.id, quick.id);
    }

    /// A client that leaves takes its event subscription with it.
    #[tokio::test]
    async fn a_closed_connection_is_released() {
        let (_dir, socket_path) = temp_socket();
        let server = BridgeServer::new(&socket_path);
        let bus = server.event_bus();
        let _handle = server.start().await.unwrap();
        let wait_for = |n: usize| {
            let bus = bus.clone();
            async move {
                for _ in 0..100 {
                    if bus.subscriber_count() == n {
                        return true;
                    }
                    tokio::time::sleep(std::time::Duration::from_millis(20)).await;
                }
                false
            }
        };
        let client = mtw_ipc::connect(&socket_path).await.unwrap();
        assert!(wait_for(1).await, "the connection should subscribe");
        drop(client);
        assert!(wait_for(0).await, "the connection should be gone");
    }
}
