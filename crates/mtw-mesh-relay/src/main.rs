//! A relay for invited endpoints only. It passes on sealed messages and
//! writes nothing down: no log, no file, no addresses.
//!
//! ALLOW  endpoint ids, separated by commas. Without any it lets nobody in.
//! BIND   where to listen, [::]:8080 by default. Plain HTTP: whoever hosts it
//!        must put TLS in front, or keep it on this machine.

use std::{
    collections::HashMap,
    net::SocketAddr,
    num::NonZeroU32,
    sync::{Arc, Mutex},
};

use iroh_base::EndpointId;
use iroh_relay::server::{
    Access, AccessControl, ClientRateLimit, ClientRequest, ConnectionId, RelayConfig, Server,
    ServerConfig,
};

/// A figure's Kernl that drops and calls again may overlap itself for a while.
const CONNECTIONS_EACH: usize = 4;

#[derive(Debug)]
struct Invited(Mutex<HashMap<EndpointId, Vec<ConnectionId>>>);

impl AccessControl for Invited {
    /// The relay has already checked that the caller holds the key.
    async fn on_connect(&self, request: &ClientRequest) -> Access {
        let mut all = self.0.lock().unwrap_or_else(|e| e.into_inner());
        match all.get_mut(&request.endpoint_id()) {
            Some(open) if open.len() < CONNECTIONS_EACH => {
                open.push(request.connection_id());
                Access::Allow
            }
            _ => Access::Deny { reason: None },
        }
    }

    fn on_disconnect(&self, endpoint: EndpointId, connection: ConnectionId) {
        let mut all = self.0.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(open) = all.get_mut(&endpoint) {
            open.retain(|c| *c != connection);
        }
    }
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let bind: SocketAddr = std::env::var("BIND")
        .unwrap_or_else(|_| "[::]:8080".into())
        .parse()?;
    let allow = std::env::var("ALLOW").unwrap_or_default();
    let mut invited = HashMap::new();
    for id in allow.split(',').map(str::trim).filter(|s| !s.is_empty()) {
        // One mistyped id must not pass unnoticed.
        invited.insert(
            id.parse::<EndpointId>().map_err(|_| "ALLOW: not an id")?,
            vec![],
        );
    }
    println!("invited: {}", invited.len());

    let mut relay = RelayConfig::new(bind);
    relay.access = Arc::new(Invited(Mutex::new(invited)));
    let mut rate = ClientRateLimit::new(NonZeroU32::new(256 * 1024).unwrap());
    rate.max_burst_bytes = NonZeroU32::new(1024 * 1024);
    relay.limits.client_rx = Some(rate);
    let mut config = ServerConfig::default();
    config.relay = Some(relay);
    let server = Server::spawn(config).await?;
    println!("port: {}", server.http_addr().ok_or("no address")?.port());

    let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    tokio::select! { _ = term.recv() => {}, _ = tokio::signal::ctrl_c() => {} }
    server.shutdown().await?;
    Ok(())
}
