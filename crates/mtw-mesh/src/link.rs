//! One relationship: one key of ours, one peer, one relay.
//!
//! Every relationship has its own endpoint and its own key, so two people we
//! know cannot compare notes and find out we are the same.

use std::sync::Arc;
use std::time::{Duration, Instant};

use iroh::endpoint::{
    presets, Connection, IdleTimeout, IncomingAddr, PortmapperConfig, QuicTransportConfig,
    RecvStream, SendStream, VarInt,
};
use iroh::{Endpoint, EndpointAddr, EndpointId, RelayMode, RelayUrl, SecretKey, Watcher};
use tokio::net::TcpStream;
use tokio::sync::{mpsc, watch, Mutex, Notify};
use tokio::task::JoinSet;

use iroh::{dns::DnsResolver, tls::CaTlsConfig};
use serde_json::Value;

use crate::wire::{Pace, Refused, Role};

pub const ALPN: &[u8] = b"mtw/mesh/1";
const HANDSHAKE: Duration = Duration::from_secs(10);
/// While there is no relay, how often we look whether it is back.
const LOOK: Duration = Duration::from_secs(2);
/// The longest wait between two fresh starts that led nowhere.
const PATIENCE: Duration = Duration::from_secs(5);
/// The same, when the relay said that we are not invited.
const UNINVITED: Duration = Duration::from_secs(30);
/// A call this old is worth starting over when the other side knocks.
const STALE: Duration = Duration::from_secs(2);
/// How long a peer that broke the rules is ignored.
pub const PENALTY: Duration = Duration::from_secs(5);
/// A connection that ends sooner than this counts as a failed call.
const SETTLED: Duration = Duration::from_secs(5);
/// How long the last words may take after we hang up.
const LAST_WORDS: Duration = Duration::from_secs(1);
const FIRST_WAIT: Duration = Duration::from_millis(250);
const LONGEST_WAIT: Duration = Duration::from_secs(15);

#[derive(Debug)]
pub enum Event {
    /// A connection began. Everything until `Down` carries its number.
    Up(u64),
    Down(u64),
    Msg(u64, Value),
    /// Someone was turned away.
    Refused(&'static str),
}

enum Out {
    /// For one connection only, or for whichever is there.
    Send(Option<u64>, Vec<u8>),
    HangUp(u64),
}

/// The connection in use, by its number.
type Now = Arc<std::sync::Mutex<Option<(u64, Connection)>>>;

pub struct Link {
    pub id: EndpointId,
    role: Role,
    out: mpsc::Sender<Out>,
    now: Now,
    endpoint: Arc<std::sync::Mutex<Endpoint>>,
    tasks: Vec<tokio::task::JoinHandle<()>>,
}

fn transport() -> QuicTransportConfig {
    QuicTransportConfig::builder()
        .max_concurrent_bidi_streams(VarInt::from_u32(0))
        .max_concurrent_uni_streams(VarInt::from_u32(1))
        .stream_receive_window(VarInt::from_u32(64 * 1024))
        .receive_window(VarInt::from_u32(128 * 1024))
        .datagram_receive_buffer_size(None)
        .send_observed_address_reports(false)
        .receive_observed_address_reports(false)
        // A machine that vanishes says no goodbye: this is how long we take to notice.
        .keep_alive_interval(Duration::from_secs(3))
        .max_idle_timeout(IdleTimeout::try_from(Duration::from_secs(10)).ok())
        .build()
}

/// Only this machine's own name servers: never a public one behind its back.
fn names() -> DnsResolver {
    DnsResolver::builder()
        .with_system_defaults()
        .disable_fallback()
        .build()
}

/// The only way this crate opens an endpoint: through a relay, with no socket
/// of its own and nobody told where it is.
pub async fn endpoint(key: SecretKey, relay: RelayUrl) -> Result<Endpoint, String> {
    endpoint_trusting(key, relay, CaTlsConfig::default()).await
}

/// Only tests bring their own certificate authority.
async fn endpoint_trusting(
    key: SecretKey,
    relay: RelayUrl,
    ca: CaTlsConfig,
) -> Result<Endpoint, String> {
    Endpoint::builder(presets::Minimal)
        .ca_tls_config(ca)
        .dns_resolver(names())
        .secret_key(key)
        .alpns(vec![ALPN.to_vec()])
        .relay_mode(RelayMode::custom([relay]))
        .clear_ip_transports()
        .clear_address_lookup()
        .portmapper_config(PortmapperConfig::Disabled)
        .transport_config(transport())
        .bind()
        .await
        .map_err(|e| e.to_string())
}

/// Over TLS, or in the clear to this machine only. In the clear, anyone on the
/// way would see who talks to whom.
pub fn relay_address(raw: &str) -> Option<RelayUrl> {
    let url: RelayUrl = raw.parse().ok()?;
    let here = matches!(url.host_str(), Some("127.0.0.1" | "localhost" | "[::1]"));
    let plain = url.username().is_empty() && url.password().is_none();
    let sealed = url.scheme() == "https" || (url.scheme() == "http" && here);
    (plain && sealed).then_some(url)
}

impl Link {
    pub async fn open(
        key: SecretKey,
        peer: EndpointId,
        relay: RelayUrl,
        role: Role,
        events: mpsc::Sender<Event>,
    ) -> Result<Link, String> {
        Self::open_trusting(key, peer, relay, role, events, CaTlsConfig::default()).await
    }

    #[doc(hidden)]
    pub async fn open_trusting(
        key: SecretKey,
        peer: EndpointId,
        relay: RelayUrl,
        role: Role,
        events: mpsc::Sender<Event>,
        ca: CaTlsConfig,
    ) -> Result<Link, String> {
        let endpoint = endpoint_trusting(key.clone(), relay.clone(), ca.clone()).await?;
        let id = endpoint.id();
        if id == peer {
            return Err("peer is ourselves".into());
        }
        let (out, out_rx) = mpsc::channel(256);
        // The newest verified connection. Writer and reader follow it.
        let (live, live_rx) = watch::channel::<Option<Connection>>(None);
        let live = Arc::new(live);
        let barred: Arc<Mutex<Option<Instant>>> = Arc::default();
        let now = Now::default();

        let line = Line {
            peer,
            relay,
            live,
            live_rx: live_rx.clone(),
            barred: barred.clone(),
            events: events.clone(),
        };
        let endpoint = Arc::new(std::sync::Mutex::new(endpoint));
        let again = move |relay: RelayUrl| endpoint_trusting(key.clone(), relay, ca.clone());
        let tasks = vec![
            tokio::spawn(talk(role, live_rx, out_rx, now.clone(), barred, events)),
            tokio::spawn(tend(endpoint.clone(), line, again)),
        ];
        Ok(Link {
            id,
            role,
            out,
            now,
            endpoint,
            tasks,
        })
    }

    /// Queue a message. False when it does not pass the rules or the other
    /// side is not keeping up; the caller decides what to do about it.
    pub fn send(&self, on: Option<u64>, msg: &Value) -> bool {
        self.role
            .encode(msg)
            .is_ok_and(|f| self.out.try_send(Out::Send(on, f)).is_ok())
    }

    /// Never waits: whoever is hung up on may have stopped reading, and the
    /// other links share this process.
    pub fn hang_up(&self, on: Option<u64>) {
        let now = self.now.lock().unwrap().clone();
        let Some((n, conn)) = now.filter(|(n, _)| on.is_none_or(|on| on == *n)) else {
            return;
        };
        // What was already queued goes first, if they take it in time.
        let _ = self.out.try_send(Out::HangUp(n));
        tokio::spawn(async move {
            tokio::time::sleep(LAST_WORDS).await;
            conn.close(VarInt::from_u32(0), b"bye");
        });
    }

    pub async fn close(self) {
        for t in &self.tasks {
            t.abort();
        }
        let endpoint = self.endpoint.lock().unwrap().clone();
        let _ = tokio::time::timeout(LAST_WORDS, endpoint.close()).await;
    }
}

/// What outlives an endpoint when it is replaced by a fresh one.
struct Line {
    peer: EndpointId,
    relay: RelayUrl,
    live: Arc<watch::Sender<Option<Connection>>>,
    live_rx: watch::Receiver<Option<Connection>>,
    barred: Arc<Mutex<Option<Instant>>>,
    events: mpsc::Sender<Event>,
}

/// Keep one endpoint working. When iroh loses its relay it tries ever more
/// slowly, up to 16 seconds and more apart, and cannot be told to hurry. So we
/// look for the relay ourselves and start afresh as soon as it answers.
async fn tend<F, R>(slot: Arc<std::sync::Mutex<Endpoint>>, line: Line, again: F)
where
    F: Fn(RelayUrl) -> R,
    R: std::future::Future<Output = Result<Endpoint, String>>,
{
    let mut patience = LOOK;
    loop {
        let endpoint = slot.lock().unwrap().clone();
        // Dropped, and so stopped, with this turn or with the link.
        let mut work = JoinSet::new();
        // One side dials, so two never cross. The other only knocks.
        let dials = endpoint.id().as_bytes() < line.peer.as_bytes();
        let knocked = dials.then(|| Arc::new(Notify::new()));
        work.spawn(accept(
            endpoint.clone(),
            line.peer,
            line.live.clone(),
            line.barred.clone(),
            line.events.clone(),
            knocked.clone(),
        ));
        let to = EndpointAddr::new(line.peer).with_relay_url(line.relay.clone());
        let (live, live_rx) = (line.live.clone(), line.live_rx.clone());
        match knocked {
            Some(knocked) => work.spawn(dial(
                endpoint.clone(),
                to,
                live,
                live_rx,
                line.barred.clone(),
                knocked,
            )),
            None => work.spawn(knock(endpoint.clone(), to, live_rx)),
        };
        stranded(&endpoint, &line, &mut patience).await;
        drop(work);
        // Gone before the next one arrives: the relay keeps one line per key.
        let _ = tokio::time::timeout(Duration::from_secs(1), endpoint.close()).await;
        let fresh = loop {
            match again(line.relay.clone()).await {
                Ok(fresh) => break fresh,
                Err(_) => tokio::time::sleep(LOOK).await,
            }
        };
        *slot.lock().unwrap() = fresh;
    }
}

/// Returns when the relay answers and yet this endpoint is not on it, with no
/// connection left that could still be saved.
async fn stranded(endpoint: &Endpoint, line: &Line, patience: &mut Duration) {
    let on = || {
        endpoint
            .home_relay_status()
            .get()
            .iter()
            .any(|r| r.is_connected())
    };
    // Each link at its own moment, so that a relay coming back is not mobbed.
    let own = Duration::from_millis(endpoint.id().as_bytes()[0].into());
    let mut pause = *patience;
    loop {
        tokio::time::sleep(pause + own).await;
        if on() {
            *patience = LOOK;
            pause = LOOK;
            continue;
        }
        pause = LOOK;
        // A short cut is healed by iroh without anybody noticing. Let it.
        let open = |c: &Connection| c.close_reason().is_none();
        if line.live_rx.borrow().as_ref().is_some_and(open) {
            continue;
        }
        if !answers(&line.relay).await {
            // Nobody there: a fresh start would be no better.
            *patience = LOOK;
            continue;
        }
        // It may be connecting at this very moment.
        tokio::time::sleep(Duration::from_millis(500)).await;
        if !on() {
            // It answers but does not take us in, perhaps on purpose: ask less.
            let status = endpoint.home_relay_status().get();
            let denied = status.iter().any(|r| r.auth_denied_reason().is_some());
            *patience = (*patience * 2).min(if denied { UNINVITED } else { PATIENCE });
            return;
        }
    }
}

async fn answers(relay: &RelayUrl) -> bool {
    let Some(port) = relay.port_or_known_default() else {
        return false;
    };
    let Ok(ip) = names().resolve_host(relay, false, LOOK).await else {
        return false;
    };
    let reached = tokio::time::timeout(LOOK, TcpStream::connect((ip, port))).await;
    matches!(reached, Ok(Ok(_)))
}

async fn accept(
    endpoint: Endpoint,
    peer: EndpointId,
    live: Arc<watch::Sender<Option<Connection>>>,
    barred: Arc<Mutex<Option<Instant>>>,
    events: mpsc::Sender<Event>,
    knocked: Option<Arc<Notify>>,
) {
    while let Some(incoming) = endpoint.accept().await {
        // The relay says who is calling. A stranger gets no answer at all, so
        // they do not even learn that somebody is here.
        let known = matches!(incoming.remote_addr(), IncomingAddr::Relay { endpoint_id, .. } if endpoint_id == peer);
        if !known {
            incoming.ignore();
            let _ = events.try_send(Event::Refused("stranger"));
            continue;
        }
        if barred.lock().await.is_some_and(|t| t.elapsed() < PENALTY) {
            incoming.ignore();
            continue;
        }
        // We are the one who dials: this only says that they are there now.
        if let Some(knocked) = &knocked {
            incoming.ignore();
            knocked.notify_one();
            continue;
        }
        let Ok(accepting) = incoming.accept() else {
            continue;
        };
        let live = live.clone();
        let events = events.clone();
        tokio::spawn(async move {
            let Ok(Ok(conn)) = tokio::time::timeout(HANDSHAKE, accepting).await else {
                return;
            };
            // The relay's word is not proof. The handshake is.
            if conn.remote_id() != peer {
                conn.close(VarInt::from_u32(1), b"");
                let _ = events.try_send(Event::Refused("stranger"));
                return;
            }
            live.send_replace(Some(conn));
        });
    }
}

async fn dial(
    endpoint: Endpoint,
    to: EndpointAddr,
    live: Arc<watch::Sender<Option<Connection>>>,
    mut current: watch::Receiver<Option<Connection>>,
    barred: Arc<Mutex<Option<Instant>>>,
    knocked: Arc<Notify>,
) {
    let mut wait = FIRST_WAIT;
    loop {
        let conn = current.borrow_and_update().clone();
        if let Some(conn) = conn.filter(|c| c.close_reason().is_none()) {
            let begun = Instant::now();
            conn.closed().await;
            if begun.elapsed() >= SETTLED {
                wait = FIRST_WAIT;
            }
            // Always a pause, longer each time they end it right away. It also
            // lets `talk` say whether they broke the rules.
            tokio::time::sleep(wait).await;
            wait = (wait * 2).min(LONGEST_WAIT);
        }
        // The penalty holds no matter which side calls.
        let since = barred.lock().await.map(|t| t.elapsed());
        if let Some(left) = since.and_then(|t| PENALTY.checked_sub(t)) {
            tokio::time::sleep(left).await;
        }
        // A call to someone who was away is repeated ever more slowly, so a
        // knock starts it over. One just begun is left to finish.
        let begun = Instant::now();
        let stale = async {
            loop {
                knocked.notified().await;
                if begun.elapsed() >= STALE {
                    return;
                }
            }
        };
        // `connect` only succeeds if the other side proves it holds that key.
        tokio::select! {
            called = tokio::time::timeout(HANDSHAKE, endpoint.connect(to.clone(), ALPN)) => {
                if let Ok(Ok(conn)) = called {
                    live.send_replace(Some(conn));
                    continue;
                }
            }
            _ = stale => continue,
        }
        tokio::select! {
            _ = tokio::time::sleep(wait) => wait = (wait * 2).min(LONGEST_WAIT),
            _ = knocked.notified() => wait = FIRST_WAIT,
        }
    }
}

/// Tell the one who dials that we are here. They never answer: they call.
async fn knock(
    endpoint: Endpoint,
    to: EndpointAddr,
    mut current: watch::Receiver<Option<Connection>>,
) {
    let mut wait = FIRST_WAIT;
    loop {
        let conn = current.borrow_and_update().clone();
        if let Some(conn) = conn.filter(|c| c.close_reason().is_none()) {
            conn.closed().await;
            wait = FIRST_WAIT;
        }
        let turn = async {
            let _ = tokio::time::timeout(HANDSHAKE, endpoint.connect(to.clone(), ALPN)).await;
            tokio::time::sleep(wait).await;
        };
        tokio::select! {
            _ = turn => wait = (wait * 2).min(LONGEST_WAIT),
            gone = current.changed() => if gone.is_err() { return } else { current.mark_changed() },
        }
    }
}

/// One connection at a time, from beginning to end, so that nothing of one
/// can be taken for part of the next.
async fn talk(
    role: Role,
    mut live: watch::Receiver<Option<Connection>>,
    mut out: mpsc::Receiver<Out>,
    now: Now,
    barred: Arc<Mutex<Option<Instant>>>,
    events: mpsc::Sender<Event>,
) {
    let mut n = 0u64;
    loop {
        let conn = live.borrow_and_update().clone();
        if let Some(conn) = conn.filter(|c| c.close_reason().is_none()) {
            // They may never allow us a stream.
            let opened = tokio::time::timeout(HANDSHAKE, conn.open_uni()).await;
            if opened.is_err() {
                conn.close(VarInt::from_u32(0), b"");
            }
            if let Ok(Ok(stream)) = opened {
                n += 1;
                *now.lock().unwrap() = Some((n, conn.clone()));
                let _ = events.send(Event::Up(n)).await;
                tokio::select! {
                    why = listen(role, &conn, n, &events) => if let Err(why) = why {
                        *barred.lock().await = Some(Instant::now());
                        conn.close(VarInt::from_u32(2), why.why().as_bytes());
                        let _ = events.send(Event::Refused(why.why())).await;
                    },
                    _ = write(stream, n, &mut out) => conn.close(VarInt::from_u32(0), b"bye"),
                    gone = live.changed() => {
                        conn.close(VarInt::from_u32(0), b"replaced");
                        if gone.is_err() { return }
                        live.mark_changed();
                    }
                }
                *now.lock().unwrap() = None;
                let _ = events.send(Event::Down(n)).await;
            }
        }
        loop {
            tokio::select! {
                gone = live.changed() => if gone.is_err() { return } else { live.mark_changed(); break },
                // Said to nobody.
                o = out.recv() => if o.is_none() { return },
            }
        }
    }
}

/// Ends when told to hang up, or when the other side is gone.
async fn write(mut stream: SendStream, n: u64, out: &mut mpsc::Receiver<Out>) {
    while let Some(o) = out.recv().await {
        match o {
            Out::Send(on, frame) if on.is_none_or(|on| on == n) => {
                if stream.write_all(&frame).await.is_err() {
                    return;
                }
            }
            Out::HangUp(on) if on == n => {
                // Let the last words arrive.
                let _ = stream.finish();
                let _ = tokio::time::timeout(Duration::from_millis(500), stream.stopped()).await;
                return;
            }
            _ => {}
        }
    }
}

async fn listen(
    role: Role,
    conn: &Connection,
    n: u64,
    events: &mpsc::Sender<Event>,
) -> Result<(), Refused> {
    let (max, burst, rate) = role.hears();
    let Ok(mut stream) = conn.accept_uni().await else {
        return Ok(());
    };
    let mut pace = Pace::new(Instant::now(), burst, rate);
    loop {
        let Some(frame) = frame(&mut stream, max).await? else {
            conn.close(VarInt::from_u32(0), b"");
            return Ok(());
        };
        pace.take(Instant::now())?;
        let msg = role.decode(&frame)?;
        if events.send(Event::Msg(n, msg)).await.is_err() {
            return Ok(());
        }
    }
}

async fn frame(stream: &mut RecvStream, max: usize) -> Result<Option<Vec<u8>>, Refused> {
    let mut len = [0u8; 4];
    if stream.read_exact(&mut len).await.is_err() {
        return Ok(None);
    }
    let len = u32::from_be_bytes(len) as usize;
    if len > max {
        return Err(Refused::TooBig);
    }
    let mut body = vec![0u8; len];
    if stream.read_exact(&mut body).await.is_err() {
        return Ok(None);
    }
    Ok(Some(body))
}

#[cfg(test)]
mod tests {
    use super::relay_address;

    #[test]
    fn a_relay_in_the_clear_is_only_for_this_machine() {
        for ok in [
            "https://relay.example",
            "https://relay.example:8443",
            "http://127.0.0.1:3340",
            "http://localhost:3340",
            "http://[::1]:3340",
        ] {
            assert!(relay_address(ok).is_some(), "{ok}");
        }
        for no in [
            "http://relay.example",
            "http://127.0.0.1.relay.example",
            "http://localhost@relay.example",
            "https://user:secret@relay.example",
            "ftp://127.0.0.1",
            "relay.example",
            "",
        ] {
            assert!(relay_address(no).is_none(), "{no}");
        }
    }
}
