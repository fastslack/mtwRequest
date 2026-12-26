//! A bridge that outlives the process it talks to.
//!
//! [`UnixBridge`] is one connection. When the other side restarts, or starts
//! after this one, somebody has to connect again: this does it on the first
//! call that finds no live connection.
//!
//! A call that was waiting when the connection closed fails and is not sent
//! again, since the other side may already have acted on it.

use std::sync::Arc;

use async_trait::async_trait;
use mtw_core::MtwError;
use tokio::sync::Mutex;

use crate::unix::UnixBridge;
use crate::MtwBridge;

pub struct ReconnectingBridge {
    path: String,
    timeout_ms: u64,
    /// Held while connecting, so callers that arrive together share one
    /// connection.
    current: Mutex<Option<Arc<UnixBridge>>>,
}

impl ReconnectingBridge {
    pub fn new(path: impl Into<String>, timeout_ms: u64) -> Self {
        Self {
            path: path.into(),
            timeout_ms,
            current: Mutex::new(None),
        }
    }

    /// The live connection, or a new one.
    pub async fn connect(&self) -> Result<Arc<UnixBridge>, MtwError> {
        let mut current = self.current.lock().await;
        if let Some(bridge) = current.as_ref().filter(|b| !b.is_closed()) {
            return Ok(bridge.clone());
        }
        *current = None;
        let bridge = Arc::new(UnixBridge::connect(&self.path, self.timeout_ms).await?);
        *current = Some(bridge.clone());
        Ok(bridge)
    }
}

#[async_trait]
impl MtwBridge for ReconnectingBridge {
    async fn call_tool(
        &self,
        name: &str,
        args: serde_json::Value,
    ) -> Result<serde_json::Value, MtwError> {
        self.connect().await?.call_tool(name, args).await
    }

    async fn health(&self) -> Result<bool, MtwError> {
        match self.connect().await {
            Ok(bridge) => bridge.health().await,
            Err(_) => Ok(false),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::{read_frame_length, BridgeRequest};
    use mtw_ipc::{IpcListener, IpcStream};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    async fn answer_one(stream: &mut IpcStream) {
        let mut len = [0u8; 4];
        stream.read_exact(&mut len).await.unwrap();
        let mut payload = vec![0u8; read_frame_length(&len)];
        stream.read_exact(&mut payload).await.unwrap();
        let req: BridgeRequest = rmp_serde::from_slice(&payload).unwrap();
        let body = rmp_serde::to_vec_named(&crate::protocol::BridgeResponse {
            id: req.id,
            result: Some(serde_json::json!("ok")),
            error: None,
        })
        .unwrap();
        let mut frame = (body.len() as u32).to_be_bytes().to_vec();
        frame.extend_from_slice(&body);
        stream.write_all(&frame).await.unwrap();
    }

    #[tokio::test]
    async fn it_connects_late_and_again_after_a_restart() {
        let dir = tempfile::tempdir().unwrap();
        let endpoint = mtw_ipc::unique_test_endpoint(dir.path(), "again");
        let bridge = ReconnectingBridge::new(&endpoint, 5000);
        let args = serde_json::json!({});

        // Nobody there yet.
        assert!(bridge.call_tool("x", args.clone()).await.is_err());
        assert!(!bridge.health().await.unwrap());

        let mut listener = IpcListener::bind(&endpoint).unwrap();
        let (first, stream) = tokio::join!(bridge.call_tool("x", args.clone()), async {
            let mut stream = listener.accept().await.unwrap();
            answer_one(&mut stream).await;
            stream
        });
        assert_eq!(first.unwrap(), "ok");

        // The other side restarts. The reader sees the end a moment later.
        drop(stream);
        while !bridge.current.lock().await.as_ref().unwrap().is_closed() {
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        let (again, _stream) = tokio::join!(bridge.call_tool("x", args), async {
            let mut stream = listener.accept().await.unwrap();
            answer_one(&mut stream).await;
            stream
        });
        assert_eq!(again.unwrap(), "ok");
    }

    #[tokio::test]
    async fn calls_made_together_share_one_connection() {
        let dir = tempfile::tempdir().unwrap();
        let endpoint = mtw_ipc::unique_test_endpoint(dir.path(), "share");
        let _listener = IpcListener::bind(&endpoint).unwrap();
        let bridge = ReconnectingBridge::new(&endpoint, 5000);
        let (a, b) = tokio::join!(bridge.connect(), bridge.connect());
        assert!(Arc::ptr_eq(&a.unwrap(), &b.unwrap()));
    }
}
