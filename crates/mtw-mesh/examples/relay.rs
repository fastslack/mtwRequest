//! A relay for the trial. Loopback, no TLS, so what it sees can be recorded.
use iroh_relay::server::{RelayConfig, Server, ServerConfig};

#[tokio::main]
async fn main() {
    let mut config = ServerConfig::default();
    config.relay = Some(RelayConfig::new((std::net::Ipv4Addr::LOCALHOST, 0)));
    let server = Server::spawn(config).await.expect("relay");
    println!("{}", server.http_addr().expect("address").port());
    // Until the parent closes stdin.
    let _ = tokio::io::copy(&mut tokio::io::stdin(), &mut tokio::io::sink()).await;
}
