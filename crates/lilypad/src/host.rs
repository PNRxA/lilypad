use crate::{
    Error, Peer, PeerTable,
    net::Directory,
    tunnel::pump,
    wire::{Code, HEARTBEAT},
};
use iroh::{
    Endpoint, SecretKey, Watcher,
    endpoint::{Connection, RecvStream, SendStream, VarInt},
};
use serde::{Deserialize, Serialize};
use std::{
    collections::HashMap,
    fs, io,
    net::{Ipv4Addr, Ipv6Addr, SocketAddr},
    path::{Path, PathBuf},
    sync::{Arc, Mutex, PoisonError},
    time::{Duration, Instant},
};
use tokio::{
    net::{TcpSocket, TcpStream},
    sync::{Semaphore, watch},
    task::JoinSet,
    time::{sleep, sleep_until, timeout},
};
use tokio_util::sync::CancellationToken;

/// Connections a guest may open in a burst, and how quickly it may open more.
const BURST: u32 = 20;
const PACE: Duration = Duration::from_millis(200);
/// Guests that have not said hello yet.
const WAITING: usize = 32;
const HELLO_TIME: Duration = Duration::from_secs(10);
const RETRY: Duration = Duration::from_secs(3);
/// Tokens are good for much longer.
const RENEW: Duration = Duration::from_secs(3600);
/// For what is still on its way when the host closes.
const DRAIN: Duration = Duration::from_secs(1);

/// The first thing a guest says.
#[derive(Serialize, Deserialize)]
pub(crate) struct Hello {
    pub code: Code,
    pub game: String,
    pub version: String,
}

/// Why the host ends a connection, as QUIC close codes. 0 is a guest leaving.
pub(crate) mod bye {
    pub const CLOSED: u32 = 1;
    pub const FULL: u32 = 2;
    pub const GAME: u32 = 3;
    /// With the host's version as the reason.
    pub const VERSION: u32 = 4;
    pub const CODE: u32 = 5;
    pub const NONSENSE: u32 = 6;
}

#[derive(Clone, Debug)]
pub struct HostOptions {
    /// Guests at a time; more are told that the game is full.
    pub max_guests: usize,
    /// Never connect directly, so guests do not see this computer's address. Slower.
    pub relay_only: bool,
    /// Keeps the host's key in this file (created if missing), and with it the code. For dedicated servers.
    /// One file per running server; whoever has the file can pose as the server. Without it every session has
    /// a new key and a new code, so old codes let nobody in.
    pub identity: Option<PathBuf>,
}

impl Default for HostOptions {
    fn default() -> Self {
        HostOptions { max_guests: 32, relay_only: false, identity: None }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HostStatus {
    Starting,
    /// Friends can join.
    Online,
    /// Not reachable for new guests at the moment; trying again by itself. Those with a direct connection play on.
    Retrying(Error),
    /// Given up. Only for what trying again would not change.
    Failed(Error),
}

struct State {
    code: watch::Sender<Option<Code>>,
    status: watch::Sender<HostStatus>,
    guests: Mutex<HashMap<usize, Connection>>,
}

impl State {
    fn guests(&self) -> std::sync::MutexGuard<'_, HashMap<usize, Connection>> {
        self.guests.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// A game that is online. Dropping it takes the game offline.
pub struct Hosting {
    state: Arc<State>,
    peers: PeerTable,
    stop: CancellationToken,
    _running: Arc<crate::Inner>,
}

impl Hosting {
    /// The code for friends, once there is one. It stays the same while this value lives.
    pub fn code(&self) -> Option<Code> {
        *self.state.code.borrow()
    }

    pub fn status(&self) -> HostStatus {
        self.state.status.borrow().clone()
    }

    /// Everyone connected at the moment.
    pub fn peers(&self) -> Vec<Peer> {
        self.state.guests().values().map(|c| self.peers.describe(c)).collect()
    }

    /// Waits until friends can join. Works in any async runtime.
    pub async fn online(&self) -> Result<Code, Error> {
        let mut status = self.state.status.subscribe();
        let settled = status.wait_for(|s| matches!(s, HostStatus::Online | HostStatus::Failed(_))).await;
        match settled.as_deref() {
            Ok(HostStatus::Failed(e)) => Err(e.clone()),
            _ => self.code().ok_or(Error::HostGone),
        }
    }

    /// The same as dropping it. Stop the game server first, so its last words still reach the guests.
    pub fn close(self) {}
}

impl Drop for Hosting {
    fn drop(&mut self) {
        self.stop.cancel();
    }
}

pub(crate) struct Host {
    pub directory: Arc<Directory>,
    pub game: String,
    pub version: String,
    pub target: SocketAddr,
    pub options: HostOptions,
    pub peers: PeerTable,
}

impl Host {
    pub fn start(self, running: Arc<crate::Inner>) -> Hosting {
        let state = Arc::new(State {
            code: watch::Sender::new(None),
            status: watch::Sender::new(HostStatus::Starting),
            guests: Mutex::default(),
        });
        let stop = running.stop.child_token();
        let (s, token, peers) = (state.clone(), stop.clone(), self.peers.clone());
        running.spawn(async move {
            if let Err(e) = self.run(&s, token).await {
                tracing::warn!("cannot host: {e:?}");
                s.status.send_replace(HostStatus::Failed(e));
            }
        });
        Hosting { state, peers, stop, _running: running }
    }

    async fn run(self, state: &Arc<State>, stop: CancellationToken) -> Result<(), Error> {
        let key = match &self.options.identity {
            Some(path) => identity(path).map_err(|e| {
                Error::Local(format!("the identity file {} cannot be used: {e}", path.display()))
            })?,
            None => SecretKey::generate(),
        };
        let retrying = |e: Error| {
            tracing::debug!("not online: {e:?}");
            state.status.send_replace(HostStatus::Retrying(e));
        };
        let keep = self.options.identity.is_some();
        let register = || self.directory.register(&key, &self.game, &self.version, keep);
        let first = loop {
            let answer = tokio::select! {
                _ = stop.cancelled() => return Ok(()),
                answer = register() => answer,
            };
            match answer {
                Ok(first) => break first,
                Err(e @ (Error::Local(_) | Error::ServerNotTrusted)) => return Err(e),
                Err(e) => retrying(e),
            }
            tokio::select! {
                _ = stop.cancelled() => return Ok(()),
                _ = sleep(RETRY) => {}
            }
        };

        let endpoint = self.directory.endpoint(key.clone(), &first.relay, self.options.relay_only).await?;
        let mut relay = endpoint.home_relay_status();
        let connected = |relay: &[iroh::endpoint::RelayStatus]| relay.iter().any(|r| r.is_connected());
        let mut linked = connected(&relay.get());
        let mut registered: Result<Code, Error> = Ok(first.code);
        let mut renewed = Instant::now();
        let mut next = tokio::time::Instant::now() + HEARTBEAT;
        let mut linked_by = Some(next);
        let host = Arc::new(self);
        let waiting = Arc::new(Semaphore::new(WAITING));
        let mut guests = JoinSet::new();
        let cut = CancellationToken::new();

        loop {
            match &registered {
                Ok(code) if linked => {
                    state.code.send_replace(Some(*code));
                    state.status.send_replace(HostStatus::Online);
                    linked_by = None;
                }
                // On the first attempt it only takes a moment.
                Ok(_) if linked_by.is_some_and(|t| t > tokio::time::Instant::now()) => {}
                Ok(_) => retrying(Error::ServerUnreachable),
                Err(e) => retrying(e.clone()),
            }
            tokio::select! {
                _ = stop.cancelled() => break,
                changed = relay.updated() => match changed {
                    Ok(now) => {
                        let before = std::mem::replace(&mut linked, connected(&now));
                        if before && !linked {
                            // Perhaps the server has restarted, and forgotten us.
                            registered = Err(Error::ServerUnreachable);
                            next = tokio::time::Instant::now();
                        }
                    }
                    Err(_) => return Err(Error::Local("the network endpoint stopped".into())),
                },
                _ = sleep_until(next) => {
                    let answer = tokio::select! {
                        _ = stop.cancelled() => break,
                        answer = host.directory.register(&key, &host.game, &host.version, keep) => answer,
                    };
                    next = tokio::time::Instant::now() + if answer.is_ok() { HEARTBEAT } else { RETRY };
                    registered = match answer {
                        Ok(r) => {
                            if renewed.elapsed() > RENEW {
                                renewed = Instant::now();
                                let config = host.directory.relay(&r.relay)?;
                                endpoint.insert_relay(config.url.clone(), config).await;
                            }
                            Ok(r.code)
                        }
                        Err(e) => Err(e),
                    };
                }
                Some(_) = guests.join_next() => {}
                incoming = endpoint.accept() => {
                    let Some(incoming) = incoming else {
                        return Err(Error::Local("the network endpoint stopped".into()));
                    };
                    let Ok(permit) = waiting.clone().try_acquire_owned() else {
                        incoming.refuse();
                        continue;
                    };
                    let (host, state, cut) = (host.clone(), state.clone(), cut.clone());
                    guests.spawn(async move {
                        let hello = timeout(HELLO_TIME, async {
                            let conn = incoming.await.ok()?;
                            let first = conn.accept_bi().await.ok()?;
                            host.welcome(&conn, first, &state).await.then_some(conn)
                        });
                        let guest = hello.await.ok().flatten();
                        drop(permit);
                        if let Some(conn) = guest {
                            host.serve(&conn, &cut).await;
                            state.guests().remove(&conn.stable_id());
                        }
                    });
                }
            }
        }

        let unlist = timeout(3 * DRAIN, host.directory.close(&key));
        let dismiss = async {
            let _ = timeout(DRAIN, host.drained(state)).await;
            cut.cancel();
            for conn in state.guests().values() {
                conn.close(VarInt::from_u32(bye::CLOSED), b"");
            }
        };
        let _ = tokio::join!(unlist, dismiss);
        guests.shutdown().await;
        close(&endpoint).await;
        Ok(())
    }

    /// Checks a new guest and answers. True if they may stay; they are on the list then.
    async fn welcome(&self, conn: &Connection, hello: (SendStream, RecvStream), state: &State) -> bool {
        let (mut send, mut recv) = hello;
        let refuse = |code: u32, reason: &str| {
            conn.close(VarInt::from_u32(code), reason.as_bytes());
            false
        };
        let hello = recv.read_to_end(1024).await.ok();
        let Some(hello) = hello.and_then(|h| serde_json::from_slice::<Hello>(&h).ok()) else {
            return refuse(bye::NONSENSE, "");
        };
        if hello.game != self.game {
            return refuse(bye::GAME, "");
        }
        if Some(hello.code) != *state.code.borrow() {
            return refuse(bye::CODE, "");
        }
        if hello.version != self.version {
            return refuse(bye::VERSION, &self.version);
        }
        {
            let mut guests = state.guests();
            if guests.len() >= self.options.max_guests {
                return refuse(bye::FULL, "");
            }
            guests.insert(conn.stable_id(), conn.clone());
        }
        // From here on the caller takes them off the list again, also if this fails.
        let _ = send.write_all(b"1").await;
        let _ = send.finish();
        tracing::info!("guest {} joined", crate::PeerId(conn.remote_id()));
        true
    }

    /// Connects a guest's streams to the game server until the guest is gone.
    async fn serve(self: &Arc<Self>, conn: &Connection, cut: &CancellationToken) {
        let mut tunnels = JoinSet::new();
        let mut paid_until = Instant::now();
        loop {
            let (send, recv) = tokio::select! {
                _ = cut.cancelled() => break,
                Some(_) = tunnels.join_next() => continue,
                stream = conn.accept_bi() => match stream {
                    Ok(stream) => stream,
                    Err(e) => {
                        tracing::info!("guest {} left: {e}", crate::PeerId(conn.remote_id()));
                        break;
                    }
                },
            };
            // Those in a hurry wait. QUIC limits how many of their streams wait with them.
            let now = Instant::now();
            paid_until = paid_until.max(now) + PACE;
            if let Some(wait) = paid_until.checked_duration_since(now + PACE * BURST) {
                sleep(wait).await;
            }
            let (host, conn) = (self.clone(), conn.clone());
            tunnels.spawn(async move { host.tunnel(conn, send, recv).await });
        }
        // Streams still deliver what they have when the guest has left. Not if we are the one to leave.
        let _ =
            timeout(DRAIN, cut.run_until_cancelled(async { while tunnels.join_next().await.is_some() {} }))
                .await;
    }

    async fn tunnel(&self, conn: Connection, mut send: SendStream, mut recv: RecvStream) {
        // Sent by the guest only to announce the stream.
        if recv.read_exact(&mut [0]).await.is_err() {
            return;
        }
        let attempt = async {
            let near = self.target.ip().is_loopback();
            let (socket, source) = match self.target {
                SocketAddr::V4(_) if near => (TcpSocket::new_v4()?, Ipv4Addr::LOCALHOST.into()),
                SocketAddr::V4(_) => (TcpSocket::new_v4()?, Ipv4Addr::UNSPECIFIED.into()),
                SocketAddr::V6(_) if near => (TcpSocket::new_v6()?, Ipv6Addr::LOCALHOST.into()),
                SocketAddr::V6(_) => (TcpSocket::new_v6()?, Ipv6Addr::UNSPECIFIED.into()),
            };
            // Bound first, so the table knows the address before the game can see it.
            socket.bind(SocketAddr::new(source, 0))?;
            let from = socket.local_addr()?;
            self.peers.insert(from, conn);
            match socket.connect(self.target).await {
                Ok(tcp) => Ok((tcp, from)),
                Err(e) => {
                    self.peers.ended(from);
                    Err(e)
                }
            }
        };
        match attempt.await as io::Result<(TcpStream, SocketAddr)> {
            Ok((tcp, from)) => {
                let _forget = Forget(&self.peers, from);
                pump(tcp, send, recv).await;
            }
            Err(e) => {
                tracing::warn!("the game server at {} does not answer: {e}", self.target);
                let _ = send.reset(VarInt::from_u32(1));
            }
        }
    }

    /// Resolves when no tunnel is open any more.
    async fn drained(&self, state: &State) {
        while self.peers.any_open(|c| state.guests().contains_key(&c.stable_id())) {
            sleep(Duration::from_millis(10)).await;
        }
    }
}

/// Also when the task is aborted.
struct Forget<'a>(&'a PeerTable, SocketAddr);

impl Drop for Forget<'_> {
    fn drop(&mut self) {
        self.0.ended(self.1);
    }
}

pub(crate) async fn close(endpoint: &Endpoint) {
    let _ = timeout(Duration::from_secs(1), endpoint.close()).await;
}

/// The key in this file, or a new one.
pub fn identity(path: &Path) -> io::Result<SecretKey> {
    match fs::read_to_string(path) {
        Ok(text) => text.trim().parse().map_err(|_| io::Error::other("it does not contain a key")),
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            if let Some(dir) = path.parent() {
                fs::create_dir_all(dir)?;
            }
            let key = SecretKey::generate();
            let mut options = fs::OpenOptions::new();
            options.write(true).create_new(true);
            #[cfg(unix)]
            std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
            let mut file = options.open(path)?;
            io::Write::write_all(&mut file, data_encoding::HEXLOWER.encode(&key.to_bytes()).as_bytes())?;
            file.sync_all()?;
            Ok(key)
        }
        Err(e) => Err(e),
    }
}
