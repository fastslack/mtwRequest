//! A peer that does not follow the rules. Written against iroh directly, so
//! none of our own checks hold it back.
//! Env: KEY (hex), PEER, RELAY, MODE. Prints how the other side ended it.
use std::time::Duration;

use iroh::endpoint::{presets, Connection};
use iroh::{Endpoint, EndpointAddr, EndpointId, RelayMode, RelayUrl, SecretKey};
use mtw_mesh::link::ALPN;

fn env(k: &str) -> String {
    std::env::var(k).unwrap_or_else(|_| panic!("{k}"))
}

async fn raw(conn: &Connection, bodies: &[Vec<u8>]) -> bool {
    let Ok(mut s) = conn.open_uni().await else {
        return false;
    };
    for b in bodies {
        let mut f = (b.len() as u32).to_be_bytes().to_vec();
        f.extend(b);
        if s.write_all(&f).await.is_err() {
            return false;
        }
    }
    // Keep the stream alive: an early finish would end the test by itself.
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_secs(30)).await;
        drop(s);
    });
    true
}

#[tokio::main]
async fn main() {
    let mut key = [0u8; 32];
    hex::decode_to_slice(env("KEY"), &mut key).unwrap();
    let relay: RelayUrl = env("RELAY").parse().unwrap();
    let peer: EndpointId = env("PEER").parse().unwrap();
    let mode = env("MODE");
    let mut b = Endpoint::builder(presets::Minimal)
        .secret_key(SecretKey::from_bytes(&key))
        .alpns(vec![ALPN.to_vec()])
        .relay_mode(RelayMode::custom([relay.clone()]));
    if mode == "leaky" {
        // What iroh does by default, plus an address nobody else has.
        b = b.external_addr("203.0.113.77:4477".parse().unwrap());
    } else {
        b = b.clear_ip_transports();
    }
    let ep = b.bind().await.unwrap();
    let to = EndpointAddr::new(peer).with_relay_url(relay);
    let conn = match tokio::time::timeout(Duration::from_secs(6), ep.connect(to, ALPN)).await {
        Ok(Ok(c)) => c,
        Ok(Err(e)) => return println!("no_connection {e}"),
        Err(_) => return println!("no_answer"),
    };
    let say = |t: &str| format!(r#"{{"t":"say","text":"{t}"}}"#).into_bytes();
    match mode.as_str() {
        "go" => {
            raw(&conn, &[br#"{"t":"watch","on":true}"#.to_vec()]).await;
        }
        "file" => {
            raw(
                &conn,
                &[br#"{"t":"read_file","path":"/etc/passwd"}"#.to_vec()],
            )
            .await;
        }
        "extra" => {
            raw(
                &conn,
                &[br#"{"t":"say","text":"hola","run":"ls"}"#.to_vec()],
            )
            .await;
        }
        "hidden" => {
            raw(&conn, &[br#"{"t":"say","text":"a\u202eb"}"#.to_vec()]).await;
        }
        "big" => {
            raw(&conn, &[vec![b'a'; 200_000]]).await;
        }
        "flood" => {
            raw(
                &conn,
                &(0..500)
                    .map(|i| say(&format!("flood {i}")))
                    .collect::<Vec<_>>(),
            )
            .await;
        }
        "streams" => {
            raw(&conn, &[say("one stream")]).await;
            let second = tokio::time::timeout(Duration::from_secs(2), conn.open_uni())
                .await
                .is_ok();
            let both = tokio::time::timeout(Duration::from_secs(2), conn.open_bi())
                .await
                .is_ok();
            return println!("second_stream={second} two_way_stream={both}");
        }
        _ => {
            raw(&conn, &[say("hello from outside")]).await;
        }
    }
    match tokio::time::timeout(Duration::from_secs(4), conn.closed()).await {
        Ok(why) => println!("closed {why}"),
        Err(_) => println!("still_open"),
    }
    for p in conn.paths().iter() {
        println!("path ip={} relay={}", p.is_ip(), p.is_relay());
    }
}
