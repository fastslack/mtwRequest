//! The relay as it would be on the internet: behind a host that puts TLS in
//! front, for invited endpoints only. Everything stays on this machine.
//! Needs `cargo build --release` in crates/mtw-mesh-relay first.

use std::{path::Path, process::Stdio, sync::Arc, time::Duration};

use iroh::{tls::CaTlsConfig, RelayUrl, SecretKey};
use mtw_mesh::{
    link::{Event, Link},
    wire::Role,
};
use tokio::{io::AsyncBufReadExt, net::TcpListener, sync::mpsc};
use tokio_rustls::{
    rustls::{
        pki_types::{CertificateDer, PrivateKeyDer},
        ServerConfig,
    },
    TlsAcceptor,
};

/// TLS in front of a plain port, as a hosting company does it.
async fn front(port: u16) -> (u16, CertificateDer<'static>) {
    let c = rcgen::generate_simple_self_signed(vec!["localhost".into()]).unwrap();
    let cert = c.cert.der().clone();
    let key = PrivateKeyDer::try_from(c.signing_key.serialize_der()).unwrap();
    let config = ServerConfig::builder_with_provider(Arc::new(
        tokio_rustls::rustls::crypto::ring::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .unwrap()
    .with_no_client_auth()
    .with_single_cert(vec![cert.clone()], key)
    .unwrap();
    let tls = TlsAcceptor::from(Arc::new(config));
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let at = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        while let Ok((tcp, _)) = listener.accept().await {
            let tls = tls.clone();
            tokio::spawn(async move {
                let (Ok(mut a), Ok(mut b)) = (
                    tls.accept(tcp).await,
                    tokio::net::TcpStream::connect(("127.0.0.1", port)).await,
                ) else {
                    return;
                };
                let _ = tokio::io::copy_bidirectional(&mut a, &mut b).await;
            });
        }
    });
    (at, cert)
}

async fn relay(allow: String) -> (tokio::process::Child, u16) {
    let bin = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../mtw-mesh-relay/target/release/mtw-mesh-relay");
    let mut child = tokio::process::Command::new(bin)
        .env_clear()
        .env("ALLOW", allow)
        .env("BIND", "127.0.0.1:0")
        .stdout(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .expect("build crates/mtw-mesh-relay first");
    let mut lines = tokio::io::BufReader::new(child.stdout.take().unwrap()).lines();
    loop {
        let line = lines.next_line().await.unwrap().expect("a port");
        if let Some(p) = line.strip_prefix("port: ") {
            return (child, p.parse().unwrap());
        }
    }
}

/// Whether two endpoints meet and one message arrives.
async fn meet(a: &SecretKey, b: &SecretKey, url: &str, ca: CaTlsConfig, wait: u64) -> bool {
    let url: RelayUrl = url.parse().unwrap();
    let (ta, mut ra) = mpsc::channel(64);
    let (tb, mut rb) = mpsc::channel(64);
    let open = |k: &SecretKey, p: &SecretKey, t| {
        Link::open_trusting(
            k.clone(),
            p.public(),
            url.clone(),
            Role::Talk,
            t,
            ca.clone(),
        )
    };
    let la = open(a, b, ta).await.unwrap();
    let lb = open(b, a, tb).await.unwrap();
    let met = tokio::time::timeout(Duration::from_secs(wait), async {
        while !matches!(ra.recv().await, Some(Event::Up(_))) {}
        assert!(la.send(None, &serde_json::json!({"t":"say","text":"hola"})));
        while !matches!(rb.recv().await, Some(Event::Msg(_, m)) if m["text"] == "hola") {}
    })
    .await
    .is_ok();
    la.close().await;
    lb.close().await;
    met
}

fn key(n: u8) -> SecretKey {
    SecretKey::from_bytes(&[n; 32])
}

#[tokio::test(flavor = "multi_thread")]
async fn only_the_invited_and_only_with_a_certificate_we_trust() {
    let (a, b, c, d, e, f) = (key(1), key(2), key(3), key(4), key(5), key(6));
    let (_relay, plain) = relay(format!("{},{}", a.public(), b.public())).await;
    let (port, cert) = front(plain).await;
    let url = format!("https://localhost:{port}");
    let ours = CaTlsConfig::custom_roots([cert]);
    let (invited, stranger, fake) = tokio::join!(
        meet(&a, &b, &url, ours.clone(), 20),
        meet(&d, &c, &url, ours, 8),
        meet(&e, &f, &url, CaTlsConfig::default(), 8),
    );
    assert!(invited, "the invited meet");
    assert!(!stranger, "nobody else does");
    assert!(
        !fake,
        "nor through a relay whose certificate is not trusted"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_relay_without_a_list_lets_nobody_in() {
    let (_relay, plain) = relay(String::new()).await;
    let url = format!("http://127.0.0.1:{plain}");
    assert!(!meet(&key(7), &key(8), &url, CaTlsConfig::default(), 6).await);
}
