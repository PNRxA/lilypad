use crate::{
    Error, HostId, Route,
    host::{Hello, bye, close},
    net::Directory,
    peers::route,
    tunnel::pump,
    wire::{Code, Join, alpn, old_alpn},
};
use iroh::{
    Endpoint, EndpointAddr, SecretKey,
    endpoint::{
        ConnectError, ConnectOptions, ConnectingError, Connection, ConnectionError, TransportErrorCode,
        VarInt,
    },
};
use std::{
    net::{Ipv4Addr, SocketAddr},
    sync::{Arc, OnceLock},
    time::Duration,
};
use tokio::{net::TcpListener, sync::watch, task::JoinSet, time::timeout};
use tokio_util::sync::CancellationToken;

/// From finding the host to its welcome.
const CONNECT_TIME: Duration = Duration::from_secs(15);

#[derive(Clone, Copy, Debug, Default)]
pub struct JoinOptions {
    /// Never connect directly, so the host does not see this computer's address. Slower. If the host is relay only,
    /// this side is in any case; see [`Joining::relay_only`].
    pub relay_only: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum JoinStatus {
    Connecting,
    Connected {
        /// Connect to this as if the game server ran on this computer.
        addr: SocketAddr,
        route: Route,
        /// Round trip to the host's computer.
        ping: Duration,
    },
    /// It did not work, or it is over. Join again with the same code to try again.
    Ended(Error),
}

#[derive(Clone)]
enum State {
    Connecting,
    Connected(SocketAddr, Connection),
    Ended(Error),
}

/// A way to a friend's game. Dropping it closes the connection.
pub struct Joining {
    state: watch::Receiver<State>,
    host: Arc<OnceLock<HostId>>,
    relay_only: Arc<OnceLock<bool>>,
    stop: CancellationToken,
    _running: Arc<crate::Inner>,
}

impl Joining {
    pub fn status(&self) -> JoinStatus {
        match &*self.state.borrow() {
            State::Connecting | State::Connected(..) if self.stop.is_cancelled() => {
                JoinStatus::Ended(Error::shut_down())
            }
            State::Connecting => JoinStatus::Connecting,
            State::Connected(addr, conn) => {
                let (route, ping) = route(conn);
                JoinStatus::Connected { addr: *addr, route, ping }
            }
            State::Ended(e) => JoinStatus::Ended(e.clone()),
        }
    }

    /// The public key of the host, who has proven to own it. There from the moment this is connected, and still when it
    /// has ended. Compare or sign it to be sure that nobody sits in between; see [`HostId`].
    pub fn host_id(&self) -> Option<HostId> {
        self.host.get().copied()
    }

    /// Has the host hidden everyone's address, with [`crate::HostOptions::relay_only`]? Then this side is relay only
    /// as well, whatever its own options say. `None` until the lilypad server has answered; still there when this has
    /// ended. It says nothing about this side's own option, and hosts before 0.1.5 hide only themselves: that is
    /// `Some(false)`.
    pub fn relay_only(&self) -> Option<bool> {
        self.relay_only.get().copied()
    }

    /// `ws://127.0.0.1:<port>/`, once connected.
    pub fn url(&self) -> Option<String> {
        match self.status() {
            JoinStatus::Connected { addr, .. } => Some(format!("ws://{addr}/")),
            _ => None,
        }
    }

    /// Waits for the address to connect to. Works in any async runtime.
    pub async fn connected(&self) -> Result<SocketAddr, Error> {
        match self.when(|s| !matches!(s, State::Connecting)).await {
            _ if self.stop.is_cancelled() => Err(Error::shut_down()),
            State::Connected(addr, _) => Ok(addr),
            State::Ended(e) => Err(e),
            State::Connecting => Err(Error::TimedOut),
        }
    }

    /// Waits until it is over and says why. Works in any async runtime.
    pub async fn ended(&self) -> Error {
        match self.when(|s| matches!(s, State::Ended(_))).await {
            State::Ended(e) => e,
            _ if self.stop.is_cancelled() => Error::shut_down(),
            _ => Error::HostGone,
        }
    }

    async fn when(&self, settled: impl Fn(&State) -> bool) -> State {
        let mut state = self.state.clone();
        let now = state.wait_for(|s| settled(s)).await.map(|s| s.clone());
        now.unwrap_or_else(|_| self.state.borrow().clone())
    }

    /// The same as dropping it.
    pub fn close(self) {}
}

impl Drop for Joining {
    fn drop(&mut self) {
        self.stop.cancel();
    }
}

/// Says that it is over even if the task panics.
struct Tell(watch::Sender<State>);

impl Drop for Tell {
    fn drop(&mut self) {
        self.0.send_if_modified(|s| {
            let sudden = !matches!(s, State::Ended(_));
            if sudden {
                *s = State::Ended(Error::Local("the connection has stopped".into()));
            }
            sudden
        });
    }
}

pub(crate) struct Guest {
    pub directory: Arc<Directory>,
    pub game: String,
    pub version: String,
    pub code: Code,
    pub options: JoinOptions,
}

impl Guest {
    pub fn start(self, running: Arc<crate::Inner>) -> Joining {
        let (tell, state) = watch::channel(State::Connecting);
        let stop = running.stop.child_token();
        let token = stop.clone();
        let host = Arc::new(OnceLock::new());
        let relay_only = Arc::new(OnceLock::new());
        let (proven, hidden) = (host.clone(), relay_only.clone());
        running.spawn(async move {
            let tell = Tell(tell);
            let end = self.run(&tell.0, &proven, &hidden, token).await;
            tell.0.send_replace(State::Ended(end));
        });
        Joining { state, host, relay_only, stop, _running: running }
    }

    async fn run(
        self,
        tell: &watch::Sender<State>,
        proven: &OnceLock<HostId>,
        hidden: &OnceLock<bool>,
        stop: CancellationToken,
    ) -> Error {
        let key = SecretKey::generate();
        let request = Join {
            guest: key.public(),
            game: self.game,
            version: self.version,
            code: self.code,
            obeys_relay_only: true,
            knows_tag: true,
        };
        let found = tokio::select! {
            _ = stop.cancelled() => return Error::shut_down(),
            found = self.directory.join(&request) => match found {
                Ok(found) => found,
                Err(e) => return e,
            },
        };
        let _ = hidden.set(found.relay_only);
        // From here on, or never: an endpoint tells the other side its addresses as soon as they are connected.
        let relay_only = self.options.relay_only || found.relay_only;
        // Hosts before 0.2.0 only know the second one.
        let alpns = (alpn(&found.host, found.relay_only, &request.code), old_alpn(found.relay_only));
        let endpoint = match self.directory.endpoint(key, &found.relay, relay_only).await {
            Ok(endpoint) => endpoint,
            Err(e) => return e,
        };
        let session = async {
            let relay = self.directory.relay(&found.relay)?;
            let host = EndpointAddr::new(found.host).with_relay_url(relay.url.clone());
            let hello = Hello { code: request.code, game: request.game, version: request.version };
            let conn = timeout(CONNECT_TIME, knock(&endpoint, host, alpns, &hello));
            let conn = conn.await.map_err(|_| Error::TimedOut)??;
            let local = |e: std::io::Error| Error::Local(e.to_string());
            let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.map_err(local)?;
            let addr = listener.local_addr().map_err(local)?;
            // Not what the directory says, but what TLS has checked.
            let _ = proven.set(HostId(conn.remote_id()));
            tell.send_replace(State::Connected(addr, conn.clone()));
            Ok(forward(listener, conn).await)
        };
        let end = tokio::select! {
            _ = stop.cancelled() => Error::shut_down(),
            end = session => end.unwrap_or_else(|e| e),
        };
        close(&endpoint).await;
        end
    }
}

/// Connects and introduces itself. The connection is to the owner of the host's key or to nobody.
async fn knock(
    endpoint: &Endpoint,
    host: EndpointAddr,
    (alpn, old): (Vec<u8>, &[u8]),
    hello: &Hello,
) -> Result<Connection, Error> {
    let options = ConnectOptions::new().with_additional_alpns(vec![old.to_vec()]);
    let conn = async { Ok(endpoint.connect_with_opts(host, &alpn, options).await?.await?) };
    let conn = conn.await.map_err(|e: ConnectError| {
        tracing::debug!("connect: {e:?}");
        if is_wrong_tag(&e) { Error::CodeNotFound } else { Error::TimedOut }
    })?;
    let greeting = async {
        let (mut send, mut recv) = conn.open_bi().await.ok()?;
        send.write_all(&serde_json::to_vec(hello).ok()?).await.ok()?;
        send.finish().ok()?;
        recv.read_exact(&mut [0]).await.ok()
    };
    match greeting.await {
        Some(()) => Ok(conn),
        None => Err(farewell(conn.closed().await)),
    }
}

/// The host speaks neither protocol. Usually it has got another code since the directory answered. It could also have
/// become relay only, or stopped being so; asking the directory again, as for any code, helps with that, too.
fn is_wrong_tag(e: &ConnectError) -> bool {
    /// `no_application_protocol` in TLS.
    const ALERT: u8 = 120;
    let ConnectError::Connecting { source: ConnectingError::ConnectionError { source, .. }, .. } = e else {
        return false;
    };
    matches!(source, ConnectionError::ConnectionClosed(c) if c.error_code == TransportErrorCode::crypto(ALERT))
}

async fn forward(listener: TcpListener, conn: Connection) -> Error {
    let mut tunnels = JoinSet::new();
    loop {
        tokio::select! {
            end = conn.closed() => {
                // Whatever has arrived already still goes to the game.
                let rest = async { while tunnels.join_next().await.is_some() {} };
                let _ = timeout(Duration::from_secs(1), rest).await;
                return farewell(end);
            }
            Some(_) = tunnels.join_next() => {}
            tcp = listener.accept() => match tcp {
                Ok((tcp, _)) => {
                    let conn = conn.clone();
                    tunnels.spawn(async move {
                        let Ok((mut send, recv)) = conn.open_bi().await else { return };
                        // The host hears of a stream only when there is something in it, and in some games
                        // the server speaks first.
                        if send.write_all(&[0]).await.is_ok() {
                            pump(tcp, send, recv).await;
                        }
                    });
                }
                Err(e) => {
                    tracing::debug!("accept: {e}");
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
            }
        }
    }
}

fn farewell(end: ConnectionError) -> Error {
    tracing::debug!("connection ended: {end:?}");
    let ConnectionError::ApplicationClosed(end) = end else { return Error::HostGone };
    let is = |code: u32| end.error_code == VarInt::from_u32(code);
    if is(bye::FULL) {
        Error::HostFull
    } else if is(bye::GAME) {
        Error::WrongGame
    } else if is(bye::VERSION) {
        Error::VersionMismatch { host: crate::wire::shorten(&String::from_utf8_lossy(&end.reason)) }
    } else if is(bye::CODE) {
        Error::CodeNotFound
    } else if is(bye::KICKED) {
        Error::Kicked
    } else if is(bye::NOT_NOW) {
        Error::HostNotOpen
    } else if is(bye::NOT_USED) {
        Error::NotUsed
    } else {
        Error::HostGone
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_panic_is_not_kept_quiet() {
        let (tell, state) = watch::channel(State::Connecting);
        let task = tokio::spawn(async move {
            let _tell = Tell(tell);
            panic!("on purpose");
        });
        assert!(task.await.is_err());
        assert!(matches!(&*state.borrow(), State::Ended(Error::Local(_))));
    }
}
