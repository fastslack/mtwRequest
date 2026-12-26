//! The process that faces the network. One JSON object per line.
//!
//! in:  {"cmd":"link","link":"ana","key":"<hex>","peer":"<hex>","relay":"https://…"}
//!      {"cmd":"send","link":"ana","msg":{"t":"say","text":"hola"}}
//!      {"cmd":"hang_up","link":"ana"}
//!      {"cmd":"unlink","link":"ana"}
//! out: {"ev":"ready"|"up"|"down"|"msg"|"refused"|"error","link":"ana",…}
//!
//! Keys come through stdin, never as arguments, which any local user can read.
//! It ends when stdin does.

use std::collections::HashMap;

use iroh::{EndpointId, SecretKey};
use mtw_mesh::link::{relay_address, Event, Link};
use mtw_mesh::wire::Role;
use serde::Deserialize;
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::sync::mpsc;

#[derive(Deserialize)]
#[serde(tag = "cmd", rename_all = "snake_case", deny_unknown_fields)]
enum Cmd {
    Link {
        link: String,
        key: String,
        peer: String,
        relay: String,
        #[serde(default)]
        role: Role,
    },
    /// `n` ties it to one connection; without it, to whichever is there.
    Send {
        link: String,
        msg: Value,
        #[serde(default)]
        n: Option<u64>,
    },
    HangUp {
        link: String,
        #[serde(default)]
        n: Option<u64>,
    },
    Unlink {
        link: String,
    },
}

#[tokio::main]
async fn main() {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "error".into()),
        )
        .with_writer(std::io::stderr)
        .with_ansi(false)
        .init();

    let (say, mut said) = mpsc::channel::<Value>(256);
    let printer = tokio::spawn(async move {
        let mut out = tokio::io::stdout();
        while let Some(v) = said.recv().await {
            if out.write_all(format!("{v}\n").as_bytes()).await.is_err()
                || out.flush().await.is_err()
            {
                return;
            }
        }
    });

    let mut links: HashMap<String, Link> = HashMap::new();
    let mut lines = BufReader::new(tokio::io::stdin()).lines();
    while let Ok(Some(line)) = lines.next_line().await {
        let cmd = match serde_json::from_str::<Cmd>(&line) {
            Ok(c) => c,
            // Not echoed: the line may hold a key.
            Err(_) => {
                let _ = say.send(json!({"ev":"error","why":"not_a_command"})).await;
                continue;
            }
        };
        match cmd {
            Cmd::Link {
                link,
                key,
                peer,
                relay,
                role,
            } => {
                if let Some(old) = links.remove(&link) {
                    old.close().await;
                }
                match open(&link, &key, &peer, &relay, role, say.clone()).await {
                    Ok(l) => {
                        let _ = say
                            .send(json!({"ev":"ready","link":link,"id":l.id.to_string()}))
                            .await;
                        links.insert(link, l);
                    }
                    Err(why) => {
                        let _ = say.send(json!({"ev":"error","link":link,"why":why})).await;
                    }
                }
            }
            Cmd::HangUp { link, n } => {
                if let Some(l) = links.get(&link) {
                    l.hang_up(n)
                }
            }
            Cmd::Send { link, msg, n } => {
                if !links.get(&link).is_some_and(|l| l.send(n, &msg)) {
                    let _ = say
                        .send(json!({"ev":"error","link":link,"n":n,"why":"not_sent"}))
                        .await;
                }
            }
            Cmd::Unlink { link } => {
                if let Some(l) = links.remove(&link) {
                    l.close().await;
                }
            }
        }
    }
    for (_, l) in links {
        l.close().await;
    }
    drop(say);
    let _ = tokio::time::timeout(std::time::Duration::from_secs(1), printer).await;
}

async fn open(
    name: &str,
    key: &str,
    peer: &str,
    relay: &str,
    role: Role,
    say: mpsc::Sender<Value>,
) -> Result<Link, String> {
    let mut seed = [0u8; 32];
    hex::decode_to_slice(key, &mut seed).map_err(|_| "bad_key".to_string())?;
    let peer: EndpointId = peer.parse().map_err(|_| "bad_peer".to_string())?;
    let relay = relay_address(relay).ok_or("bad_relay")?;
    let (tx, mut rx) = mpsc::channel(256);
    let name = name.to_string();
    tokio::spawn(async move {
        while let Some(ev) = rx.recv().await {
            let v = match ev {
                Event::Up(n) => json!({"ev":"up","link":name,"n":n}),
                Event::Down(n) => json!({"ev":"down","link":name,"n":n}),
                Event::Msg(n, m) => json!({"ev":"msg","link":name,"n":n,"msg":m}),
                Event::Refused(why) => json!({"ev":"refused","link":name,"why":why}),
            };
            if say.send(v).await.is_err() {
                return;
            }
        }
    });
    Link::open(SecretKey::from_bytes(&seed), peer, relay, role, tx).await
}
