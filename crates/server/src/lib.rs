//! The one server that needs a forwarded port. On one port number:
//!
//! * TCP: HTTPS with the directory of codes ([`directory`]) and iroh's relay ([`relay`]). `/status` and
//!   `/healthz` also answer without TLS.
//! * UDP: address discovery ([`discovery`]), which hole punching needs.

mod directory;
mod discovery;
mod limits;
mod relay;

pub use directory::Limits;
pub use limits::Rate;
pub use relay::Budget;

use anyhow::{Context, Result};
use bytes::Bytes;
use directory::Directory;
use http_body_util::{BodyExt, Full, Limited};
use hyper::{Method, Request, Response, StatusCode, body::Incoming, service::service_fn};
use hyper_util::rt::{TokioIo, TokioTimer};
use iroh::SecretKey;
use iroh_relay::server::{
    http_server::{BytesBody, RelayServiceWithNotify},
    streams::MaybeTlsStream,
};
use lilypad::{ServerAddr, wire::*};
use limits::{Slot, Slots};
use relay::Relay;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer, pem::PemObject};
use serde::{Serialize, de::DeserializeOwned};
use std::{
    convert::Infallible,
    io,
    net::{IpAddr, Ipv4Addr, SocketAddr},
    path::PathBuf,
    sync::{
        Arc, PoisonError, RwLock,
        atomic::{AtomicU8, Ordering::Relaxed},
    },
    time::{Duration, Instant},
};
use tokio::{
    net::{TcpListener, TcpStream},
    time::timeout,
};
use tokio_rustls::TlsAcceptor;
use tokio_util::{sync::CancellationToken, task::TaskTracker};

/// For handshakes and single requests.
const PATIENCE: Duration = Duration::from_secs(10);
/// Hosts report more often than this, and may keep their connection.
const IDLE: Duration = Duration::from_secs(45);
const CHECK: Duration = Duration::from_secs(30);
const SUMMARY: Duration = Duration::from_secs(600);

/// What the TCP port speaks.
#[derive(Clone, Debug)]
pub enum Tls {
    /// HTTPS with our own key, which games find in the server address.
    Pinned,
    /// HTTPS with a certificate from an authority, as PEM files.
    Files { cert: PathBuf, key: PathBuf },
    /// HTTP, for a reverse proxy that does the HTTPS. Its `X-Forwarded-For` is believed.
    BehindProxy,
}

#[derive(Clone, Debug)]
pub struct Config {
    pub bind: SocketAddr,
    /// Where to listen for UDP if it is not the same address. The port is.
    pub udp_bind: Option<IpAddr>,
    pub key: SecretKey,
    pub tls: Tls,
    /// The UDP port as seen from outside, if it is another one.
    pub public_udp_port: Option<u16>,
    /// Where to write down which codes belong to permanent hosts.
    pub codes: Option<PathBuf>,
    pub limits: Limits,
    pub budget: Budget,
    /// Open connections in total and per address, for TCP, relay and UDP each. A network may have a few times as
    /// many as an address, and the relay no more in total than its budget has room for.
    pub connections: usize,
    pub connections_per_ip: usize,
}

impl Config {
    pub fn new(bind: SocketAddr, key: SecretKey) -> Config {
        Config {
            bind,
            udp_bind: None,
            key,
            tls: Tls::Pinned,
            public_udp_port: None,
            codes: None,
            limits: Limits::default(),
            budget: Budget { total: 4 << 20, each: 1 << 20 },
            connections: 4000,
            connections_per_ip: 64,
        }
    }

    /// So many hosts per address, and enough of everything else for them. Each has a connection to the directory and one
    /// to the relay.
    pub fn allow_hosts_per_ip(&mut self, hosts: usize) {
        self.limits.allow_hosts_per_ip(hosts);
        self.connections_per_ip = hosts.saturating_mul(2).saturating_add(24).max(64);
    }
}

const DRAINING: u8 = 1;
const DEGRADED: u8 = 2;

struct Shared {
    directory: Arc<Directory>,
    relay: Relay,
    acceptor: Option<TlsAcceptor>,
    slots: Slots,
    udp: Slots,
    /// 0 is fine.
    state: AtomicU8,
    /// From then on nobody is told that they are registered. Read for as long as a registration takes, so that none is
    /// halfway through when this changes.
    closing: RwLock<bool>,
}

pub struct Server {
    addr: SocketAddr,
    key: SecretKey,
    pinned: bool,
    shared: Arc<Shared>,
    discovery: noq::Endpoint,
    stop: CancellationToken,
    tasks: TaskTracker,
}

/// Prefers IPv6 sockets that take IPv4 as well. Without IPv6 (common in containers) it is IPv4 only.
fn bind<T>(addr: SocketAddr, listen: impl Fn(SocketAddr) -> io::Result<T>) -> io::Result<T> {
    listen(addr).or_else(|e| match addr.ip() {
        IpAddr::V6(ip) if ip.is_unspecified() => {
            listen((Ipv4Addr::UNSPECIFIED, addr.port()).into()).map_err(|_| e)
        }
        _ => Err(e),
    })
}

fn tls_config(
    chain: Vec<CertificateDer<'static>>,
    key: PrivateKeyDer<'static>,
) -> Result<rustls::ServerConfig> {
    Ok(rustls::ServerConfig::builder_with_provider(iroh_relay::tls::default_provider())
        .with_safe_default_protocol_versions()?
        .with_no_client_auth()
        .with_single_cert(chain, key)?)
}

/// A certificate that says nothing but the key.
fn own_certificate(key: &SecretKey) -> Result<rustls::ServerConfig> {
    // An Ed25519 key in PKCS #8 is this and the 32 bytes.
    let mut der =
        vec![0x30, 0x2e, 0x02, 0x01, 0x00, 0x30, 0x05, 0x06, 0x03, 0x2b, 0x65, 0x70, 0x04, 0x22, 0x04, 0x20];
    der.extend(key.to_bytes());
    let der = PrivatePkcs8KeyDer::from(der);
    let pair = rcgen::KeyPair::from_pkcs8_der_and_sign_algo(&der, &rcgen::PKCS_ED25519)?;
    let cert = rcgen::CertificateParams::new(vec!["lilypad.invalid".into()])?.self_signed(&pair)?;
    tls_config(vec![cert.der().clone()], der.into())
}

impl Server {
    /// Listens on TCP and UDP. Needs a tokio runtime.
    pub async fn start(config: Config) -> Result<Server> {
        let own = own_certificate(&config.key)?;
        let acceptor = match &config.tls {
            Tls::Pinned => Some(own.clone()),
            Tls::Files { cert, key } => {
                let chain = CertificateDer::pem_file_iter(cert).and_then(Iterator::collect);
                let chain = chain.with_context(|| format!("no certificate in {}", cert.display()))?;
                let key = PrivateKeyDer::from_pem_file(key)
                    .with_context(|| format!("no private key in {}", key.display()))?;
                Some(tls_config(chain, key)?)
            }
            Tls::BehindProxy => None,
        };
        let listener = bind(config.bind, std::net::TcpListener::bind)
            .with_context(|| format!("cannot listen on {} (TCP)", config.bind))?;
        listener.set_nonblocking(true)?;
        let addr = listener.local_addr()?;
        let listener = TcpListener::from_std(listener)?;
        let slots = || Slots::new(config.connections, config.connections_per_ip);
        let relayed =
            Slots::new(config.connections.min(config.budget.connections()), config.connections_per_ip);
        let udp_addr = SocketAddr::new(config.udp_bind.unwrap_or(addr.ip()), addr.port());
        let udp = slots();
        let discovery = discovery::listen(udp_addr, own, udp.clone())
            .with_context(|| format!("cannot listen on {udp_addr} (UDP)"))?;

        let udp_port = config.public_udp_port.unwrap_or(addr.port());
        let directory = Arc::new(Directory::new(&config.key, config.limits, udp_port, config.codes)?);
        let shared = Arc::new(Shared {
            relay: Relay::new(directory.clone(), relayed, config.budget)?,
            directory,
            acceptor: acceptor.map(|c| TlsAcceptor::from(Arc::new(c))),
            slots: match config.tls {
                // One address: the proxy's.
                Tls::BehindProxy => Slots::new(config.connections, config.connections),
                _ => slots(),
            },
            udp,
            state: AtomicU8::new(0),
            closing: RwLock::new(false),
        });
        let (stop, tasks) = (CancellationToken::new(), TaskTracker::new());
        let run = shared.clone().accept(listener, stop.clone(), tasks.clone());
        tasks.spawn(stop.clone().run_until_cancelled_owned(run));
        let s = shared.clone();
        tasks
            .spawn(stop.clone().run_until_cancelled_owned(async move { s.relay.stay_within_budget().await }));
        let s = shared.clone();
        tasks.spawn(stop.clone().run_until_cancelled_owned(async move { s.look_after().await }));
        let pinned = matches!(config.tls, Tls::Pinned);
        Ok(Server { addr, key: config.key, pinned, shared, discovery, stop, tasks })
    }

    pub fn local_addr(&self) -> SocketAddr {
        self.addr
    }

    /// What to configure games with, given the name or address people reach this server at.
    pub fn address(&self, host: &str) -> ServerAddr {
        let pins = self.pinned.then(|| *self.key.public().as_bytes()).into_iter().collect();
        ServerAddr { host: host.into(), port: self.addr.port(), pins }
    }

    /// Direct sessions go on without us; relayed ones end unless we are back within some 10 seconds.
    pub async fn shut_down(self) {
        self.shared.state.store(DRAINING, Relaxed);
        // Hosts ask again as soon as the relay is gone, and a connection that is open may still get one more answer. A
        // host that is confirmed then believes to be online, and the next server hears of it only with its next
        // heartbeat. Its code would also miss the file. So this comes first.
        *self.shared.closing.write().unwrap_or_else(PoisonError::into_inner) = true;
        self.stop.cancel();
        self.shared.save();
        self.shared.relay.service.shutdown().await;
        self.discovery.close(0u8.into(), b"");
        self.tasks.close();
        let _ = timeout(Duration::from_secs(3), async {
            self.tasks.wait().await;
            self.discovery.wait_idle().await;
        })
        .await;
    }
}

fn answer(status: StatusCode, body: &impl Serialize) -> Response<BytesBody> {
    let body = Full::new(Bytes::from(serde_json::to_vec(body).unwrap_or_default()));
    let mut response = Response::new(Box::new(body) as BytesBody);
    *response.status_mut() = status;
    let headers = response.headers_mut();
    headers.insert("content-type", hyper::header::HeaderValue::from_static("application/json"));
    headers.insert("cache-control", hyper::header::HeaderValue::from_static("no-store"));
    response
}

fn refuse(why: Refusal) -> Response<BytesBody> {
    let status = match why {
        Refusal::NotFound => StatusCode::NOT_FOUND,
        Refusal::TooMany => StatusCode::TOO_MANY_REQUESTS,
        Refusal::Full => StatusCode::SERVICE_UNAVAILABLE,
        Refusal::WrongGame | Refusal::Version { .. } => StatusCode::CONFLICT,
        Refusal::Clock { .. } | Refusal::Invalid => StatusCode::BAD_REQUEST,
    };
    answer(status, &why)
}

fn tell(result: Result<impl Serialize, Refusal>) -> Response<BytesBody> {
    match result {
        Ok(a) => answer(StatusCode::OK, &a),
        Err(e) => refuse(e),
    }
}

async fn handle<T: DeserializeOwned>(
    request: Request<Incoming>,
    f: impl FnOnce(T) -> Response<BytesBody>,
) -> Response<BytesBody> {
    let body = timeout(PATIENCE, Limited::new(request.into_body(), MAX_BODY).collect()).await;
    let parsed = body.ok().and_then(|b| b.ok()).and_then(|b| serde_json::from_slice(&b.to_bytes()).ok());
    parsed.map_or_else(|| refuse(Refusal::Invalid), f)
}

impl Shared {
    async fn accept(self: Arc<Self>, listener: TcpListener, stop: CancellationToken, tasks: TaskTracker) {
        loop {
            match listener.accept().await {
                Ok((tcp, from)) => {
                    let Some(slot) = self.slots.take(from.ip()) else { continue };
                    let serve = self.clone().serve(tcp, from.ip(), slot);
                    tasks.spawn(stop.clone().run_until_cancelled_owned(serve));
                }
                Err(e) => {
                    // Usually out of file descriptors.
                    tracing::warn!("accept: {e}");
                    tokio::time::sleep(Duration::from_millis(200)).await;
                }
            }
        }
    }

    /// Removes silent hosts and looks at whether the relay works.
    async fn look_after(&self) {
        let mut told = Instant::now();
        loop {
            self.directory.sweep();
            self.save();
            let state = match self.relay.check().await {
                Err(e) => {
                    tracing::warn!("self-check: {e:#}");
                    DEGRADED
                }
                Ok(()) => 0,
            };
            if self.is_full() {
                tracing::warn!("full: no room for more games or connections");
            }
            // Unless it says that we are closing.
            for old in [0, DEGRADED] {
                let _ = self.state.compare_exchange(old, state, Relaxed, Relaxed);
            }
            if told.elapsed() >= SUMMARY {
                told = Instant::now();
                self.sum_up();
            }
            tokio::time::sleep(CHECK).await;
        }
    }

    /// Those who are here do not suffer from it, so it is no reason to restart the server or to call it broken.
    fn is_full(&self) -> bool {
        self.directory.is_full() || self.slots.is_full() || self.relay.doorman.is_full() || self.udp.is_full()
    }

    fn sum_up(&self) {
        tracing::info!(
            hosts = self.directory.count(),
            kept_codes = self.directory.count_kept(),
            tcp = self.slots.count(),
            relayed = self.relay.doorman.count(),
            udp = self.udp.count(),
            relay_kbit_each = self.relay.limit() / 125,
            "alive"
        );
    }

    fn save(&self) {
        if let Err(e) = self.directory.save() {
            tracing::warn!("cannot write down codes: {e}");
        }
    }

    /// Closing and joining go on to the end. A host that closes is not on the list of the next server either, and those
    /// who are on ours will most likely be on that one soon, where the guest's token is good as well.
    fn register(&self, r: Register, from: IpAddr) -> Response<BytesBody> {
        let closing = self.closing.read().unwrap_or_else(PoisonError::into_inner);
        if *closing {
            // Not a `Refusal`: hosts of all versions take what they do not know for a server that is not there, keep
            // their code and try again in 3 seconds. `Full` could make them wait longer, `Invalid` ends new ones.
            return answer(StatusCode::SERVICE_UNAVAILABLE, &serde_json::json!({ "error": "draining" }));
        }
        tell(self.directory.register(r, from))
    }

    /// The relay counts its connections itself; they leave here when it has let them in.
    async fn serve(self: Arc<Self>, tcp: TcpStream, from: IpAddr, slot: Slot) {
        let slot = Arc::new(slot);
        let _ = tcp.set_nodelay(true);
        let mut first = [0];
        if !matches!(timeout(PATIENCE, tcp.peek(&mut first)).await, Ok(Ok(1))) {
            return;
        }
        // 22 starts a TLS handshake; no HTTP method does.
        let (stream, open) = match &self.acceptor {
            Some(tls) if first[0] == 22 => match timeout(PATIENCE, tls.accept(tcp)).await {
                Ok(Ok(stream)) => (MaybeTlsStream::Tls(stream), true),
                _ => return,
            },
            Some(_) => (MaybeTlsStream::Plain(tcp), false),
            None => (MaybeTlsStream::Plain(tcp), true),
        };
        let service = service_fn(move |request| {
            let (this, slot) = (self.clone(), slot.clone());
            async move { Ok::<_, Infallible>(this.respond(request, from, open, slot).await) }
        });
        let _ = hyper::server::conn::http1::Builder::new()
            .timer(TokioTimer::new())
            // Without TLS there is one question to ask, and no reason to stay.
            .header_read_timeout(if open { IDLE } else { PATIENCE })
            .keep_alive(open)
            .max_buf_size(16 * 1024)
            .serve_connection(TokioIo::new(stream), service)
            .with_upgrades()
            .await;
    }

    /// `open` is false for requests without TLS where there should be some.
    async fn respond(
        &self,
        mut request: Request<Incoming>,
        from: IpAddr,
        open: bool,
        slot: Arc<Slot>,
    ) -> Response<BytesBody> {
        // The last one is who the proxy saw; everything before is hearsay, also in lines of its own.
        let via = request.headers().get_all("x-forwarded-for").iter().next_back();
        let from = match (&self.acceptor, via) {
            (None, Some(via)) => {
                let last = via.to_str().ok().and_then(|v| v.rsplit(',').next()?.trim().parse().ok());
                last.unwrap_or(from)
            }
            _ => from,
        };
        if !self.directory.may_ask(from) {
            return refuse(Refusal::TooMany);
        }
        let path = request.uri().path().to_string();
        match (request.method(), path.as_str()) {
            (&Method::GET, "/status" | "/healthz") => {
                let (code, status) = match self.state.load(Relaxed) {
                    0 => (StatusCode::OK, "ok"),
                    DRAINING => (StatusCode::SERVICE_UNAVAILABLE, "draining"),
                    _ => (StatusCode::SERVICE_UNAVAILABLE, "degraded"),
                };
                let version = env!("CARGO_PKG_VERSION");
                let full = self.is_full();
                answer(
                    code,
                    &serde_json::json!({
                        "service": "lilypad", "status": status, "full": full, "version": version
                    }),
                )
            }
            _ if !open => refuse(Refusal::Invalid),
            (&Method::POST, REGISTER) => handle(request, |r| self.register(r, from)).await,
            (&Method::POST, CLOSE) => handle(request, |c| tell(self.directory.close(c))).await,
            (&Method::POST, JOIN) => handle(request, |j| tell(self.directory.join(j, from))).await,
            // iroh measures the distance with it, and finds the relay that way where UDP is blocked.
            (&Method::GET, "/ping") => answer(StatusCode::OK, &()),
            (&Method::GET, "/relay") => {
                let Ok(ip) = from.to_string().parse() else { return refuse(Refusal::Invalid) };
                request.headers_mut().insert(relay::FROM, ip);
                // iroh drops the request when its handshake is over, one way or the other.
                request.extensions_mut().insert(slot);
                let service = self.relay.service.clone();
                let relay = RelayServiceWithNotify::with_timeout(service, Default::default(), PATIENCE);
                let response = hyper::service::Service::call(&relay, request).await;
                response.unwrap_or_else(|_| refuse(Refusal::Invalid))
            }
            _ => refuse(Refusal::NotFound),
        }
    }
}
