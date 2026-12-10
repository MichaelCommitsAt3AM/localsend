use super::{
    engine::{ClipboardEvent, Directions, Engine, EngineError},
    secure_channel::{self, ALPN},
};
use crate::crypto::cert::fingerprint_from_cert_der;
use rustls::pki_types::{pem::PemObject, CertificateDer, ServerName};
use std::{
    collections::{BTreeMap, BTreeSet},
    net::SocketAddr,
    sync::{Arc, Mutex},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    sync::{watch, Semaphore},
    task::{JoinHandle, JoinSet},
    time::timeout,
};
use tokio_rustls::{TlsAcceptor, TlsConnector};
use tokio_util::sync::CancellationToken;

#[derive(Clone)]
pub struct PeerConfig {
    pub identity: String,
    pub address: SocketAddr,
    pub send: bool,
    pub receive: bool,
}

#[derive(Clone, Default)]
pub struct Update {
    pub revision: u64,
    pub connected: usize,
    pub connected_peers: Vec<String>,
    pub text: Option<String>,
    pub image_png: Option<String>,
    pub origin: Option<String>,
    pub error: Option<String>,
    /// Where each peer was last reached, for the app to persist: a dialer
    /// follows the peer's knocks, an acceptor sees where sessions come from.
    pub peer_addresses: Vec<(String, SocketAddr)>,
}

struct State {
    engine: Engine,
    /// The current session per peer: its id and what ends it.
    active: BTreeMap<String, (u64, CancellationToken)>,
    next_session: u64,
    connected: BTreeSet<String>,
    addresses: BTreeMap<String, SocketAddr>,
}
struct Shared {
    state: Mutex<State>,
    updates: watch::Sender<Update>,
    changed: watch::Sender<u64>,
    cancel: CancellationToken,
    /// Where the canonical initiator dials each peer it is responsible for.
    dial: BTreeMap<String, watch::Sender<SocketAddr>>,
}

/// One bounded latest-value owner shared by all direct peer connections.
/// Secrets are supplied from platform secure storage, never ordinary settings.
pub struct Runtime {
    shared: Arc<Shared>,
    worker: tokio::sync::Mutex<Option<JoinHandle<()>>>,
    pub port: u16,
}

fn wall_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .min(u64::MAX as u128) as u64
}

impl Shared {
    fn update(&self, text: Option<String>, error: Option<String>) {
        if let Ok(state) = self.state.lock() {
            self.publish_content(&state, text, None, None, error);
        }
    }
    fn publish_content(
        &self,
        state: &State,
        text: Option<String>,
        image: Option<String>,
        origin: Option<String>,
        error: Option<String>,
    ) {
        let connected: Vec<String> = state.connected.iter().cloned().collect();
        let addresses: Vec<(String, SocketAddr)> = state
            .addresses
            .iter()
            .map(|(peer, address)| (peer.clone(), *address))
            .collect();
        self.updates.send_modify(|update| {
            update.revision = update.revision.wrapping_add(1);
            update.connected = connected.len();
            update.connected_peers = connected;
            update.peer_addresses = addresses;
            // Preserve an unconsumed write across status-only updates.
            if text.is_some() || image.is_some() {
                update.text = text;
                update.image_png = image;
                update.origin = origin;
            }
            update.error = error;
        });
    }
    fn outgoing(&self, peer: &str) -> Option<ClipboardEvent> {
        self.state
            .lock()
            .ok()?
            .engine
            .outbound(peer, Instant::now())
    }
    fn receive(&self, peer: &str, event: ClipboardEvent) -> anyhow::Result<()> {
        let mut state = self
            .state
            .lock()
            .map_err(|_| anyhow::anyhow!("Clipboard state unavailable"))?;
        let own_origin = event.origin == peer;
        let accepted = match state.engine.receive(peer, event, wall_ms(), Instant::now()) {
            Ok(accepted) => accepted,
            // Receive-off must not disable the independently allowed send direction.
            Err(EngineError::Unauthorized) if own_origin => false,
            Err(error) => return Err(error.into()),
        };
        if accepted {
            let text = state.engine.latest_text(Instant::now()).map(str::to_owned);
            let image = state.engine.latest_image(Instant::now()).map(str::to_owned);
            // Engine mutation and latest-write publication share one lock. A later
            // capture cannot be overwritten by an earlier receive publication.
            self.publish_content(&state, text, image, Some(peer.to_owned()), None);
        }
        Ok(())
    }
}

impl Runtime {
    pub fn should_apply_image(&self, image: &str) -> bool {
        !self.shared.cancel.is_cancelled()
            && self.shared.state.lock().ok().is_some_and(|mut state| {
                state
                    .engine
                    .latest_image(Instant::now())
                    .is_some_and(|current| current == image)
            })
    }
    pub fn should_apply(&self, text: &str) -> bool {
        if self.shared.cancel.is_cancelled() {
            return false;
        }
        self.shared.state.lock().ok().is_some_and(|mut state| {
            state
                .engine
                .latest_text(Instant::now())
                .is_some_and(|current| current == text)
        })
    }
    pub async fn start(
        certificate: String,
        private_key: String,
        bind: SocketAddr,
        peers: Vec<PeerConfig>,
    ) -> anyhow::Result<Self> {
        Self::start_with_images(certificate, private_key, bind, peers, false).await
    }
    pub async fn start_with_images(
        certificate: String,
        private_key: String,
        bind: SocketAddr,
        peers: Vec<PeerConfig>,
        images: bool,
    ) -> anyhow::Result<Self> {
        anyhow::ensure!(
            !peers.is_empty() && peers.len() <= super::engine::MAX_PEERS,
            "Pair 1..8 clipboard peers first"
        );
        let der = CertificateDer::from_pem_slice(certificate.as_bytes())?;
        let identity = fingerprint_from_cert_der(der.as_ref());
        let mut engine = Engine::new(identity.clone())?;
        engine.set_images(images);
        let mut pins = BTreeSet::new();
        for peer in &peers {
            anyhow::ensure!(
                pins.insert(peer.identity.clone()),
                "Duplicate clipboard peer"
            );
            anyhow::ensure!(
                peer.address.port() != 0
                    && !peer.address.ip().is_unspecified()
                    && !peer.address.ip().is_multicast(),
                "Invalid clipboard peer address"
            );
            engine.trust(
                peer.identity.clone(),
                Directions {
                    send: peer.send,
                    receive: peer.receive,
                },
            )?;
        }
        let server = TlsAcceptor::from(secure_channel::server_config(
            &certificate,
            &private_key,
            pins,
        )?);
        let mut clients = Vec::new();
        let mut dial = BTreeMap::new();
        // A canonical initiator avoids two connections racing for the same pair.
        for peer in &peers {
            if identity < peer.identity {
                let (address_tx, address_rx) = watch::channel(peer.address);
                dial.insert(peer.identity.clone(), address_tx);
                clients.push((
                    peer.identity.clone(),
                    address_rx,
                    TlsConnector::from(secure_channel::client_config(
                        &certificate,
                        &private_key,
                        &peer.identity,
                    )?),
                ));
            }
        }
        let listener = TcpListener::bind(bind).await?;
        let port = listener.local_addr()?.port();
        engine.set_enabled(true);
        let (updates, _) = watch::channel(Update::default());
        let (changed, _) = watch::channel(0);
        let shared = Arc::new(Shared {
            state: Mutex::new(State {
                engine,
                active: BTreeMap::new(),
                next_session: 0,
                connected: BTreeSet::new(),
                addresses: peers
                    .iter()
                    .map(|peer| (peer.identity.clone(), peer.address))
                    .collect(),
            }),
            updates,
            changed,
            cancel: CancellationToken::new(),
            dial,
        });
        let worker_shared = shared.clone();
        let worker = tokio::spawn(async move {
            let mut tasks = JoinSet::new();
            for (peer, address, client) in clients {
                let shared = worker_shared.clone();
                tasks.spawn(async move {
                    reconnect(shared, peer, address, client).await;
                });
            }
            let slots = Arc::new(Semaphore::new(super::engine::MAX_PEERS * 2));
            let mut expiry = tokio::time::interval(Duration::from_secs(1));
            loop {
                tokio::select! {
                    biased;
                    _ = worker_shared.cancel.cancelled() => break,
                    _ = expiry.tick() => {
                        if let Ok(mut state) = worker_shared.state.lock() {
                            if !state.engine.has_content(Instant::now()) {
                                worker_shared.updates.send_modify(|update| { update.text = None; update.image_png = None; update.origin = None; });
                            }
                        }
                    }
                    Some(_) = tasks.join_next(), if !tasks.is_empty() => {},
                    result = listener.accept() => {
                        let Ok((stream, remote)) = result else {
                            worker_shared.update(None, Some("Clipboard listener unavailable".into()));
                            break;
                        };
                        let Ok(permit) = slots.clone().try_acquire_owned() else { continue; };
                        let shared = worker_shared.clone(); let server = server.clone(); let identity = identity.clone();
                        tasks.spawn(async move {
                            let _permit = permit;
                            let accepted = tokio::select! {
                                _ = shared.cancel.cancelled() => return,
                                result = timeout(Duration::from_secs(5), server.accept(stream)) => result,
                            };
                            if let Ok(Ok(tls)) = accepted {
                                if tls.get_ref().1.alpn_protocol() != Some(ALPN) { return; }
                                let Some(cert) = tls.get_ref().1.peer_certificates().and_then(|c| c.first()) else { return; };
                                let peer = fingerprint_from_cert_der(cert.as_ref());
                                if peer == identity { return; }
                                if peer > identity {
                                    // A pinned peer we dial reached us, e.g. its address probe.
                                    // It thinks the session is down, and it is reachable from
                                    // where it connected: after a network switch the saved
                                    // address may be dead, while the peer only ever accepts.
                                    retarget(&shared, &peer, remote);
                                    return;
                                }
                                note_address(&shared, &peer, remote);
                                let _ = connection(shared, peer, tls).await;
                            }
                        });
                    }
                }
            }
            worker_shared.cancel.cancel();
            tasks.abort_all();
            while tasks.join_next().await.is_some() {}
        });
        Ok(Self {
            shared,
            worker: tokio::sync::Mutex::new(Some(worker)),
            port,
        })
    }

    pub fn capture(&self, text: Option<String>) -> anyhow::Result<()> {
        self.capture_content(text, None)
    }
    pub fn capture_image(&self, image: String) -> anyhow::Result<()> {
        self.capture_content(None, Some(image))
    }
    fn capture_content(&self, text: Option<String>, image: Option<String>) -> anyhow::Result<()> {
        anyhow::ensure!(
            !self.shared.cancel.is_cancelled(),
            "Clipboard synchronization stopped"
        );
        let mut state = self
            .shared
            .state
            .lock()
            .map_err(|_| anyhow::anyhow!("Clipboard state unavailable"))?;
        let changed = match (text, image) {
            (_, Some(image)) => state.engine.capture_image(image, wall_ms(), Instant::now()),
            (Some(text), _) => state.engine.capture(text, wall_ms(), Instant::now()),
            _ => {
                state.engine.discard_content();
                Ok(false)
            }
        };
        // A new native local capture supersedes any queued remote write.
        if changed.as_ref().is_ok_and(|changed| *changed)
            || !state.engine.has_content(Instant::now())
        {
            self.shared.updates.send_modify(|u| {
                u.text = None;
                u.image_png = None;
                u.origin = None;
            });
        }
        if changed? {
            self.shared
                .changed
                .send_modify(|revision| *revision = revision.wrapping_add(1));
        }
        Ok(())
    }

    /// A single consumer pulls one latest update. No unbounded FRB stream queues.
    pub async fn next_update(&self, after: u64) -> Option<Update> {
        let mut receiver = self.shared.updates.subscribe();
        loop {
            let update = receiver.borrow_and_update().clone();
            if update.revision != after {
                self.shared.updates.send_modify(|stored| {
                    if stored.revision == update.revision {
                        stored.text = None;
                        stored.image_png = None;
                        stored.origin = None;
                    }
                });
                return Some(update);
            }
            tokio::select! {
                _ = self.shared.cancel.cancelled() => return None,
                result = receiver.changed() => if result.is_err() { return None; }
            }
        }
    }

    pub async fn stop(&self) {
        self.shared.cancel.cancel();
        if let Ok(mut state) = self.shared.state.lock() {
            state.engine.set_enabled(false);
            state.connected.clear();
        }
        self.shared.updates.send_modify(|u| {
            u.text = None;
            u.image_png = None;
            u.origin = None;
            u.connected = 0;
            u.connected_peers.clear();
        });
        if let Some(worker) = self.worker.lock().await.take() {
            let _ = worker.await;
        }
    }
}
impl Drop for Runtime {
    fn drop(&mut self) {
        self.shared.cancel.cancel();
    }
}

struct ConnectionGuard {
    shared: Arc<Shared>,
    peer: String,
    session: u64,
}
impl Drop for ConnectionGuard {
    fn drop(&mut self) {
        if let Ok(mut state) = self.shared.state.lock() {
            // A superseded session must not tear down the one that replaced it.
            if state.active.get(&self.peer).map(|(id, _)| *id) == Some(self.session) {
                state.active.remove(&self.peer);
                state.connected.remove(&self.peer);
            }
        }
        self.shared.update(None, None);
    }
}

async fn connection<S: AsyncRead + AsyncWrite + Unpin>(
    shared: Arc<Shared>,
    peer: String,
    mut stream: S,
) -> anyhow::Result<()> {
    // Newest wins: a pinned peer only opens a new session when it considers the
    // old one dead, e.g. after a network switch. Refusing it would keep a
    // half-open session, and the peer locked out, until the read timeout.
    let (session, ended) = {
        let mut state = shared
            .state
            .lock()
            .map_err(|_| anyhow::anyhow!("Clipboard state unavailable"))?;
        let session = state.next_session;
        state.next_session = session.wrapping_add(1);
        let ended = shared.cancel.child_token();
        if let Some((_, previous)) = state.active.insert(peer.clone(), (session, ended.clone())) {
            previous.cancel();
        }
        (session, ended)
    };
    let _guard = ConnectionGuard {
        shared: shared.clone(),
        peer: peer.clone(),
        session,
    };
    let clock = shared
        .state
        .lock()
        .map_err(|_| anyhow::anyhow!("Clipboard state unavailable"))?
        .engine
        .clock();
    let images = shared
        .state
        .lock()
        .map(|s| s.engine.images_enabled())
        .unwrap_or(false);
    let peer_clock = timeout(Duration::from_secs(5), async {
        stream.write_u64(clock).await?;
        stream.write_u8(u8::from(images)).await?;
        stream.flush().await?;
        let clock = stream.read_u64().await?;
        let images = stream.read_u8().await?;
        if images > 1 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "Invalid clipboard capability",
            ));
        }
        Ok::<_, std::io::Error>((clock, images == 1))
    })
    .await??;
    {
        let mut state = shared
            .state
            .lock()
            .map_err(|_| anyhow::anyhow!("Clipboard state unavailable"))?;
        anyhow::ensure!(!ended.is_cancelled(), "Clipboard session ended");
        state.engine.observe_clock(peer_clock.0, Instant::now())?;
        // Only a pinned, fully initialized session is shown as connected in the UI.
        state.connected.insert(peer.clone());
    }
    shared.update(None, None);
    let (mut reader, mut writer) = tokio::io::split(stream);
    let mut changed = shared.changed.subscribe();
    let receive = async {
        let mut bucket_start = Instant::now();
        let mut messages = 0;
        loop {
            let event = timeout(
                Duration::from_secs(65),
                secure_channel::read_message(&mut reader),
            )
            .await??;
            if bucket_start.elapsed() >= Duration::from_secs(1) {
                bucket_start = Instant::now();
                messages = 0;
            }
            messages += 1;
            anyhow::ensure!(messages <= 32, "Clipboard peer rate limit exceeded");
            if let Some(event) = event {
                shared.receive(&peer, event)?;
            }
        }
        #[allow(unreachable_code)]
        Ok::<(), anyhow::Error>(())
    };
    let send = async {
        let mut last_clock = 0;
        let mut heartbeat = tokio::time::interval(Duration::from_secs(20));
        loop {
            if let Some(event) = shared.outgoing(&peer) {
                if event.clock != last_clock && (event.image_png.is_none() || peer_clock.1) {
                    timeout(
                        Duration::from_secs(10),
                        secure_channel::write_event(&mut writer, &event),
                    )
                    .await??;
                    last_clock = event.clock;
                }
            }
            tokio::select! {
                result = changed.changed() => { result?; }
                _ = heartbeat.tick() => {
                    timeout(Duration::from_secs(10), async { writer.write_u32(0).await?; writer.flush().await }).await??;
                }
            }
        }
        #[allow(unreachable_code)]
        Ok::<(), anyhow::Error>(())
    };
    tokio::select! {
        _ = ended.cancelled() => Ok(()),
        result = async { tokio::try_join!(receive, send).map(|_| ()) } => result,
    }
}

/// Points the dialer for `peer` at the host an authenticated connection from it
/// came from, keeping the configured port, and makes it redial at once.
fn retarget(shared: &Shared, peer: &str, remote: SocketAddr) {
    let Some(dial) = shared.dial.get(peer) else {
        return;
    };
    dial.send_modify(|address| address.set_ip(remote.ip().to_canonical()));
    if note_address(shared, peer, remote) {
        shared.update(
            None,
            Some("Clipboard peer reachable at a new address; reconnecting".into()),
        );
    }
}

/// Records the host a pinned peer was reached from, keeping its configured
/// port. Returns whether it changed.
fn note_address(shared: &Shared, peer: &str, remote: SocketAddr) -> bool {
    let Ok(mut state) = shared.state.lock() else {
        return false;
    };
    let Some(address) = state.addresses.get_mut(peer) else {
        return false;
    };
    let ip = remote.ip().to_canonical();
    if address.ip() == ip {
        return false;
    }
    address.set_ip(ip);
    true
}

async fn reconnect(
    shared: Arc<Shared>,
    peer: String,
    mut address: watch::Receiver<SocketAddr>,
    client: TlsConnector,
) {
    let mut delay = 1u64;
    loop {
        let target = *address.borrow_and_update();
        let attempt = async {
            let stream = timeout(Duration::from_secs(5), TcpStream::connect(target)).await??;
            stream.set_nodelay(true)?;
            let name = ServerName::try_from("clipboard.local")?;
            let tls = timeout(Duration::from_secs(5), client.connect(name, stream)).await??;
            anyhow::ensure!(
                tls.get_ref().1.alpn_protocol() == Some(ALPN),
                "Clipboard protocol mismatch"
            );
            delay = 1;
            connection(shared.clone(), peer.clone(), tls).await
        };
        // A retarget means the peer could not reach this session: even a session
        // that still looks connected is a dead one over the old route.
        let retargeted = tokio::select! {
            _ = shared.cancel.cancelled() => return,
            _ = attempt => false,
            result = address.changed() => result.is_ok(),
        };
        if retargeted {
            delay = 1;
            continue;
        }
        shared.update(
            None,
            Some("Clipboard peer disconnected; reconnecting".into()),
        );
        let jitter = rand::random::<u64>() % 501;
        tokio::select! {
            _ = shared.cancel.cancelled() => return,
            _ = tokio::time::sleep(Duration::from_millis(delay * 1_000 + jitter)) => {},
            result = address.changed() => if result.is_ok() { delay = 1; continue; },
        }
        delay = (delay * 2).min(30);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::crypto::cert::{generate_self_signed, SelfSignedCert};
    async fn images_runtime(
        cert: &SelfSignedCert,
        peer: &SelfSignedCert,
        port: u16,
        enabled: bool,
    ) -> Runtime {
        Runtime::start_with_images(
            cert.certificate_pem.clone(),
            cert.private_key_pem.clone(),
            SocketAddr::from(([127, 0, 0, 1], 0)),
            vec![config(&peer.fingerprint, port)],
            enabled,
        )
        .await
        .unwrap()
    }
    #[tokio::test]
    async fn connected_identities_track_individual_sessions_and_clear_on_stop() {
        let mut certs = (0..3)
            .map(|_| generate_self_signed().unwrap())
            .collect::<Vec<_>>();
        certs.sort_by(|a, b| a.fingerprint.cmp(&b.fingerprint));
        let hub_cert = &certs[2];
        let hub = Runtime::start(
            hub_cert.certificate_pem.clone(),
            hub_cert.private_key_pem.clone(),
            SocketAddr::from(([127, 0, 0, 1], 0)),
            vec![
                config(&certs[0].fingerprint, 1),
                config(&certs[1].fingerprint, 1),
            ],
        )
        .await
        .unwrap();
        let first = start(&certs[0], hub_cert, hub.port).await;
        connected(&first).await;
        let second = start(&certs[1], hub_cert, hub.port).await;
        connected(&second).await;
        let update = timeout(Duration::from_secs(5), async {
            let mut revision = 0;
            loop {
                let update = hub.next_update(revision).await.unwrap();
                revision = update.revision;
                if update.connected == 2 {
                    break update;
                }
            }
        })
        .await
        .unwrap();
        assert_eq!(
            update.connected_peers,
            vec![certs[0].fingerprint.clone(), certs[1].fingerprint.clone()]
        );
        first.stop().await;
        let update = timeout(Duration::from_secs(5), async {
            let mut revision = update.revision;
            loop {
                let update = hub.next_update(revision).await.unwrap();
                revision = update.revision;
                if update.connected == 1 {
                    break update;
                }
            }
        })
        .await
        .unwrap();
        assert_eq!(update.connected_peers, vec![certs[1].fingerprint.clone()]);
        hub.stop().await;
        assert!(hub.shared.updates.borrow().connected_peers.is_empty());
        assert_eq!(hub.shared.updates.borrow().connected, 0);
        second.stop().await;
    }

    #[tokio::test]
    async fn incomplete_session_is_not_reported_as_connected() {
        let mut ca = generate_self_signed().unwrap();
        let mut cb = generate_self_signed().unwrap();
        if ca.fingerprint > cb.fingerprint {
            std::mem::swap(&mut ca, &mut cb);
        }
        let runtime = start(&cb, &ca, 1).await;
        let (stream, _stalled_peer) = tokio::io::duplex(128);
        let shared = runtime.shared.clone();
        let peer = ca.fingerprint.clone();
        let task = tokio::spawn(connection(shared.clone(), peer.clone(), stream));
        timeout(Duration::from_secs(5), async {
            while !shared.state.lock().unwrap().active.contains_key(&peer) {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        shared.update(None, None);
        assert!(shared.updates.borrow().connected_peers.is_empty());
        assert_eq!(shared.updates.borrow().connected, 0);
        task.abort();
        let _ = task.await;
        assert!(shared.state.lock().unwrap().active.is_empty());
        runtime.stop().await;
    }

    #[tokio::test]
    async fn images_round_trip_and_suppress_remote_echo_and_stale_apply() {
        let mut ca = generate_self_signed().unwrap();
        let mut cb = generate_self_signed().unwrap();
        if ca.fingerprint > cb.fingerprint {
            std::mem::swap(&mut ca, &mut cb);
        }
        let b = images_runtime(&cb, &ca, 1, true).await;
        let a = images_runtime(&ca, &cb, b.port, true).await;
        let ar = connected(&a).await;
        let br = connected(&b).await;
        let png = super::super::engine::image_fixture(123);
        a.capture_image(png.clone()).unwrap();
        let update = timeout(Duration::from_secs(5), b.next_update(br))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(update.image_png.as_deref(), Some(png.as_str()));
        assert_eq!(update.origin.as_deref(), Some(ca.fingerprint.as_str()));
        assert!(update.text.is_none());
        assert!(b.should_apply_image(&png));
        b.capture_image(png.clone()).unwrap();
        assert!(timeout(Duration::from_millis(100), a.next_update(ar))
            .await
            .is_err());
        b.capture(Some("supersedes image".into())).unwrap();
        assert!(!b.should_apply_image(&png));
        a.stop().await;
        b.stop().await;
    }
    #[tokio::test]
    async fn images_off_on_peer_skips_image_without_interrupting_text() {
        let mut ca = generate_self_signed().unwrap();
        let mut cb = generate_self_signed().unwrap();
        if ca.fingerprint > cb.fingerprint {
            std::mem::swap(&mut ca, &mut cb);
        }
        let b = images_runtime(&cb, &ca, 1, false).await;
        let a = images_runtime(&ca, &cb, b.port, true).await;
        connected(&a).await;
        let mut br = connected(&b).await;
        a.capture_image(super::super::engine::image_fixture(123))
            .unwrap();
        assert!(timeout(Duration::from_millis(100), b.next_update(br))
            .await
            .is_err());
        a.capture(Some("text still works".into())).unwrap();
        assert_eq!(receive_text(&b, &mut br).await, "text still works");
        a.stop().await;
        b.stop().await;
    }

    fn config(identity: &str, port: u16) -> PeerConfig {
        PeerConfig {
            identity: identity.into(),
            address: SocketAddr::from(([127, 0, 0, 1], port)),
            send: true,
            receive: true,
        }
    }
    async fn start(cert: &SelfSignedCert, peer: &SelfSignedCert, port: u16) -> Runtime {
        Runtime::start(
            cert.certificate_pem.clone(),
            cert.private_key_pem.clone(),
            SocketAddr::from(([127, 0, 0, 1], 0)),
            vec![config(&peer.fingerprint, port)],
        )
        .await
        .unwrap()
    }
    async fn connected(runtime: &Runtime) -> u64 {
        timeout(Duration::from_secs(5), async {
            let mut revision = 0;
            loop {
                let update = runtime.next_update(revision).await.unwrap();
                revision = update.revision;
                if update.connected == 1 {
                    return revision;
                }
            }
        })
        .await
        .unwrap()
    }
    async fn receive_text(runtime: &Runtime, after: &mut u64) -> String {
        timeout(Duration::from_secs(5), async {
            loop {
                let update = runtime.next_update(*after).await.unwrap();
                *after = update.revision;
                if let Some(text) = update.text {
                    return text;
                }
            }
        })
        .await
        .unwrap()
    }
    /// What the app's address probe does: a pinned TLS handshake, then close.
    async fn knock(from: &SelfSignedCert, to: &SelfSignedCert, port: u16) {
        let client = TlsConnector::from(
            secure_channel::client_config(
                &from.certificate_pem,
                &from.private_key_pem,
                &to.fingerprint,
            )
            .unwrap(),
        );
        let stream = TcpStream::connect(SocketAddr::from(([127, 0, 0, 1], port)))
            .await
            .unwrap();
        let name = ServerName::try_from("clipboard.local").unwrap();
        let mut tls = client.connect(name, stream).await.unwrap();
        let _ = tls.shutdown().await;
    }

    #[tokio::test]
    async fn knock_from_accepting_peer_moves_dialer_to_its_new_address() {
        let mut dialer_cert = generate_self_signed().unwrap();
        let mut acceptor_cert = generate_self_signed().unwrap();
        if dialer_cert.fingerprint > acceptor_cert.fingerprint {
            std::mem::swap(&mut dialer_cert, &mut acceptor_cert);
        }
        let acceptor = start(&acceptor_cert, &dialer_cert, 1).await;
        // The acceptor switched networks: the saved host no longer reaches it.
        let mut stale = config(&acceptor_cert.fingerprint, acceptor.port);
        stale.address = SocketAddr::from(([127, 0, 0, 2], acceptor.port));
        let dialer = Runtime::start(
            dialer_cert.certificate_pem.clone(),
            dialer_cert.private_key_pem.clone(),
            SocketAddr::from(([127, 0, 0, 1], 0)),
            vec![stale],
        )
        .await
        .unwrap();
        tokio::time::sleep(Duration::from_millis(1_500)).await;
        assert_eq!(dialer.shared.updates.borrow().connected, 0);

        knock(&acceptor_cert, &dialer_cert, dialer.port).await;
        connected(&dialer).await;
        connected(&acceptor).await;
        assert_eq!(
            *dialer.shared.dial[&acceptor_cert.fingerprint].borrow(),
            SocketAddr::from(([127, 0, 0, 1], acceptor.port))
        );
        // Reported so the app can save it and dial there after a restart.
        assert_eq!(
            dialer.shared.updates.borrow().peer_addresses,
            vec![(
                acceptor_cert.fingerprint.clone(),
                SocketAddr::from(([127, 0, 0, 1], acceptor.port))
            )]
        );
        dialer.stop().await;
        acceptor.stop().await;
    }

    #[tokio::test]
    async fn new_session_replaces_half_open_one_without_waiting_for_timeout() {
        let mut dialer_cert = generate_self_signed().unwrap();
        let mut acceptor_cert = generate_self_signed().unwrap();
        if dialer_cert.fingerprint > acceptor_cert.fingerprint {
            std::mem::swap(&mut dialer_cert, &mut acceptor_cert);
        }
        let acceptor = start(&acceptor_cert, &dialer_cert, 1).await;
        // A session whose route died: it completed the handshake, then went silent.
        let (local, mut remote) = tokio::io::duplex(1024);
        let stale = tokio::spawn(connection(
            acceptor.shared.clone(),
            dialer_cert.fingerprint.clone(),
            local,
        ));
        let clock = remote.read_u64().await.unwrap();
        remote.read_u8().await.unwrap();
        remote.write_u64(clock).await.unwrap();
        remote.write_u8(0).await.unwrap();
        remote.flush().await.unwrap();
        connected(&acceptor).await;

        let dialer = start(&dialer_cert, &acceptor_cert, acceptor.port).await;
        connected(&dialer).await;
        timeout(Duration::from_secs(5), stale)
            .await
            .expect("the half-open session is superseded")
            .unwrap()
            .unwrap();
        // The superseded session's cleanup leaves the new one in place.
        assert_eq!(
            acceptor.shared.updates.borrow().connected_peers,
            vec![dialer_cert.fingerprint.clone()]
        );
        dialer.capture(Some("after replacement".into())).unwrap();
        let mut revision = acceptor.shared.updates.borrow().revision;
        assert_eq!(
            receive_text(&acceptor, &mut revision).await,
            "after replacement"
        );
        drop(remote);
        dialer.stop().await;
        acceptor.stop().await;
    }

    #[tokio::test]
    async fn knock_from_unpinned_identity_is_rejected() {
        let mut dialer_cert = generate_self_signed().unwrap();
        let mut acceptor_cert = generate_self_signed().unwrap();
        if dialer_cert.fingerprint > acceptor_cert.fingerprint {
            std::mem::swap(&mut dialer_cert, &mut acceptor_cert);
        }
        let stranger = generate_self_signed().unwrap();
        let dialer = start(&dialer_cert, &acceptor_cert, 1).await;
        let client = TlsConnector::from(
            secure_channel::client_config(
                &stranger.certificate_pem,
                &stranger.private_key_pem,
                &dialer_cert.fingerprint,
            )
            .unwrap(),
        );
        let stream = TcpStream::connect(SocketAddr::from(([127, 0, 0, 1], dialer.port)))
            .await
            .unwrap();
        let name = ServerName::try_from("clipboard.local").unwrap();
        // TLS 1.3 reports a rejected client certificate on the first read.
        if let Ok(mut tls) = client.connect(name, stream).await {
            let mut byte = [0u8; 1];
            assert!(!matches!(tls.read(&mut byte).await, Ok(1)));
        }
        assert_eq!(
            *dialer.shared.dial[&acceptor_cert.fingerprint].borrow(),
            SocketAddr::from(([127, 0, 0, 1], 1))
        );
        dialer.stop().await;
    }

    #[tokio::test]
    async fn receive_off_keeps_connection_available_for_send() {
        let mut a_cert = generate_self_signed().unwrap();
        let mut b_cert = generate_self_signed().unwrap();
        if a_cert.fingerprint > b_cert.fingerprint {
            std::mem::swap(&mut a_cert, &mut b_cert);
        }
        let mut peer = config(&a_cert.fingerprint, 1);
        peer.receive = false;
        let b = Runtime::start(
            b_cert.certificate_pem.clone(),
            b_cert.private_key_pem.clone(),
            SocketAddr::from(([127, 0, 0, 1], 0)),
            vec![peer],
        )
        .await
        .unwrap();
        let a = start(&a_cert, &b_cert, b.port).await;
        let mut a_rev = connected(&a).await;
        let b_rev = connected(&b).await;
        a.capture(Some("not-authorized-for-receive".into()))
            .unwrap();
        assert!(timeout(Duration::from_millis(100), b.next_update(b_rev))
            .await
            .is_err());
        assert!(!b.should_apply("not-authorized-for-receive"));
        b.capture(Some("allowed-send-direction".into())).unwrap();
        assert_eq!(receive_text(&a, &mut a_rev).await, "allowed-send-direction");
        a.stop().await;
        b.stop().await;
    }
    #[tokio::test]
    async fn bidirectional_delivery_echo_suppression_restart_and_cleanup() {
        let mut a_cert = generate_self_signed().unwrap();
        let mut b_cert = generate_self_signed().unwrap();
        if a_cert.fingerprint > b_cert.fingerprint {
            std::mem::swap(&mut a_cert, &mut b_cert);
        }
        let b = start(&b_cert, &a_cert, 1).await;
        let a = start(&a_cert, &b_cert, b.port).await;
        let mut a_rev = connected(&a).await;
        let mut b_rev = connected(&b).await;
        a.capture(Some("mobile-to-desktop".into())).unwrap();
        assert_eq!(receive_text(&b, &mut b_rev).await, "mobile-to-desktop");
        assert!(b.should_apply("mobile-to-desktop"));
        b.capture(Some("mobile-to-desktop".into())).unwrap();
        assert!(timeout(Duration::from_millis(100), a.next_update(a_rev))
            .await
            .is_err());
        b.capture(Some("desktop-to-mobile".into())).unwrap();
        assert_eq!(receive_text(&a, &mut a_rev).await, "desktop-to-mobile");
        assert!(!b.should_apply("mobile-to-desktop"));
        a.stop().await;
        assert!(a.capture(Some("after-stop".into())).is_err());
        timeout(Duration::from_secs(5), async {
            loop {
                let update = b.next_update(b_rev).await.unwrap();
                b_rev = update.revision;
                if update.connected == 0 {
                    break;
                }
            }
        })
        .await
        .unwrap();
        // A process starts with a new clock, then learns the authenticated peer's
        // ordering metadata. A queued fresh copy survives that rebase.
        let restarted = start(&a_cert, &b_cert, b.port).await;
        restarted
            .capture(Some("fresh-after-restart".into()))
            .unwrap();
        assert_eq!(receive_text(&b, &mut b_rev).await, "fresh-after-restart");
        restarted.stop().await;
        b.stop().await;
        assert!(!b.should_apply("fresh-after-restart"));
        assert!(b.shared.state.lock().unwrap().active.is_empty());
    }
}
