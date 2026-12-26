//! What a friend gone bad can do to our side. The friend is written against
//! iroh directly, so none of our own checks hold it back.

use std::time::{Duration, Instant};

use iroh::endpoint::{presets, Connection, QuicTransportConfig, VarInt};
use iroh::{Endpoint, EndpointId, RelayMode, RelayUrl, SecretKey};
use iroh_relay::server::{RelayConfig, Server, ServerConfig};
use mtw_mesh::{
    link::{Event, Link, ALPN, PENALTY},
    wire::Role,
};
use serde_json::json;
use tokio::sync::mpsc;

async fn relay() -> (Server, RelayUrl) {
    let mut config = ServerConfig::default();
    config.relay = Some(RelayConfig::new((std::net::Ipv4Addr::LOCALHOST, 0)));
    let server = Server::spawn(config).await.unwrap();
    let url = format!("http://{}", server.http_addr().unwrap());
    (server, url.parse().unwrap())
}

/// Two keys, the lower id first: that one calls, the other waits.
fn keys(seed: u8) -> (SecretKey, SecretKey) {
    let (a, b) = (
        SecretKey::from_bytes(&[seed; 32]),
        SecretKey::from_bytes(&[seed + 1; 32]),
    );
    if a.public().as_bytes() < b.public().as_bytes() {
        (a, b)
    } else {
        (b, a)
    }
}

async fn rude(key: SecretKey, relay: &RelayUrl, transport: QuicTransportConfig) -> Endpoint {
    let ep = Endpoint::builder(presets::Minimal)
        .secret_key(key)
        .alpns(vec![ALPN.to_vec()])
        .relay_mode(RelayMode::custom([relay.clone()]))
        .clear_ip_transports()
        .transport_config(transport)
        .bind()
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(10), ep.online())
        .await
        .unwrap();
    ep
}

async fn open(key: SecretKey, peer: EndpointId, relay: &RelayUrl) -> (Link, mpsc::Receiver<Event>) {
    let (tx, rx) = mpsc::channel(1024);
    let link = Link::open(key, peer, relay.clone(), Role::Talk, tx)
        .await
        .unwrap();
    (link, rx)
}

async fn called(ep: &Endpoint) -> Connection {
    ep.accept().await.unwrap().await.unwrap()
}

#[tokio::test(flavor = "multi_thread")]
async fn who_breaks_the_rules_is_not_called_back_at_once() {
    let (_server, url) = relay().await;
    let (ours, theirs) = keys(11);
    let ep = rude(theirs.clone(), &url, QuicTransportConfig::default()).await;
    let (link, mut events) = open(ours, theirs.public(), &url).await;

    let conn = called(&ep).await;
    let mut s = conn.open_uni().await.unwrap();
    let body = br#"{"t":"read_file","path":"/etc/passwd"}"#;
    s.write_all(&(body.len() as u32).to_be_bytes())
        .await
        .unwrap();
    s.write_all(body).await.unwrap();
    while !matches!(
        events.recv().await.unwrap(),
        Event::Refused("not_in_the_list")
    ) {}
    let cut = Instant::now();
    tokio::time::timeout(PENALTY * 4, called(&ep))
        .await
        .expect("called again some day");
    let after = cut.elapsed();
    assert!(
        after > PENALTY - Duration::from_millis(500),
        "called back after {after:?}"
    );
    link.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn who_hangs_up_on_us_is_not_called_without_pause() {
    let (_server, url) = relay().await;
    let (ours, theirs) = keys(21);
    let ep = rude(theirs.clone(), &url, QuicTransportConfig::default()).await;
    let (link, _events) = open(ours, theirs.public(), &url).await;
    let mut calls = 0;
    let _ = tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            called(&ep).await.close(VarInt::from_u32(0), b"");
            calls += 1;
        }
    })
    .await;
    assert!((1..=13).contains(&calls), "{calls} calls in 3 s");
    link.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn who_never_reads_can_still_be_hung_up_on() {
    let (_server, url) = relay().await;
    let (ours, theirs) = keys(31);
    let narrow = QuicTransportConfig::builder()
        .stream_receive_window(VarInt::from_u32(2048))
        .build();
    let ep = rude(theirs.clone(), &url, narrow).await;
    let (link, mut events) = open(ours, theirs.public(), &url).await;
    let conn = called(&ep).await;
    while !matches!(events.recv().await.unwrap(), Event::Up(1)) {}

    let msg = json!({"t":"say","text":"x".repeat(400)});
    let mut sent = 0;
    while link.send(None, &msg) {
        sent += 1;
        tokio::time::sleep(Duration::from_millis(1)).await;
        assert!(sent < 5000, "the queue has an end");
    }
    let begun = Instant::now();
    tokio::time::timeout(Duration::from_millis(500), async { link.hang_up(None) })
        .await
        .expect("hanging up does not wait for them");
    tokio::time::timeout(Duration::from_secs(5), conn.closed())
        .await
        .expect("and it does end");
    assert!(begun.elapsed() < Duration::from_secs(5));
    link.close().await;
}
