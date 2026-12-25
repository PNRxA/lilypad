use crate::{
    Error, HostId, Peer, PeerId, PeerTable,
    net::Directory,
    tunnel::pump,
    wire::{Code, FORGET, HEARTBEAT, Registered, alpn, alpn_for_nobody},
};
use iroh::{
    Endpoint, EndpointId, SecretKey, Watcher,
    endpoint::{Connection, IncomingAddr, RecvStream, SendStream, VarInt},
};
use serde::{Deserialize, Serialize};
use std::{
    collections::{HashMap, HashSet, VecDeque},
    fs,
    future::Future,
    hash::Hash,
    io,
    net::{Ipv4Addr, Ipv6Addr, SocketAddr},
    path::{Path, PathBuf},
    pin::Pin,
    sync::{Arc, Mutex, MutexGuard, PoisonError, Weak},
    time::{Duration, Instant},
};
use tokio::{
    net::{TcpSocket, TcpStream},
    sync::{Notify, watch},
    task::JoinSet,
    time::{sleep, sleep_until, timeout},
};
use tokio_util::sync::CancellationToken;

/// Connections a guest may open in a burst, and how quickly it may open more.
const BURST: u32 = 20;
const PACE: Duration = Duration::from_millis(200);
/// Guests that have not said hello yet. Beyond that the one who has been silent for the longest has to go.
const WAITING: usize = 32;
/// Both sides say something at least every 5 seconds. A guest whose program has crashed is on the list until the
/// connection times out after 30. If the game is full, somebody who wants in need not wait for that.
const TICK: Duration = Duration::from_secs(1);
/// Ticks without a word: more than a guest who is well needs, and too many.
const DOUBTFUL: u32 = 7;
const GONE: u32 = 12;
/// The newcomer waits this long before a guest has to go. If it was this computer that had no connection, the others
/// are heard again by then. `HELLO_TIME` covers it all.
const LAST_CHANCE: Duration = Duration::from_secs(5);
/// At least so many keys of guests are remembered, and at most twice as many: some 9 MB.
const KNOWN: usize = 100_000;
const HELLO_TIME: Duration = Duration::from_secs(10);
const RETRY: Duration = Duration::from_secs(3);
/// The most between attempts if the server has no room for us, as asking more often only takes from what others at the
/// same address may ask. A host that the server knows has to be heard in time, or it is forgotten.
const RETRY_AT_MOST: Duration = Duration::from_secs(60);
const RETRY_AT_MOST_LISTED: Duration = Duration::from_secs(15);
/// Tokens are good for much longer.
const RENEW: Duration = Duration::from_secs(3600);
/// For what is still on its way when the host closes.
const DRAIN: Duration = Duration::from_secs(1);

/// What the directory says, and to which round.
type Answer = (u64, Result<Registered, Error>);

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
    /// Since 0.1.1; older guests take these for `CLOSED`.
    pub const KICKED: u32 = 7;
    pub const NOT_NOW: u32 = 8;
    /// Since 0.1.4.
    pub const NOT_USED: u32 = 9;
}

#[derive(Clone, Debug)]
pub struct HostOptions {
    /// Guests at a time; more are told that the game is full.
    pub max_guests: usize,
    /// Nobody in this session sees anybody's address, the guests' included: all connections go through the server.
    /// Slower. Needs a lilypad server and guests from 0.1.5 on: with an older server the status is `Retrying` with
    /// [`Error::ServerCannotHide`], and older guests are told to update.
    pub relay_only: bool,
    /// Keeps the host's key in this file (created if missing), and with it the code. For dedicated servers.
    /// One file per world, not per computer: of two that run with the same key, guests reach only one. Whoever has
    /// the file can pose as the server. Without it every session has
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
    /// Friends can join, unless the game has closed its doors with [`Hosting::set_open`].
    Online,
    /// Not reachable for new guests at the moment; trying again by itself. Those with a direct connection play on.
    Retrying(Error),
    /// Given up. Only for what trying again would not change.
    Failed(Error),
}

/// What the game sees, all at once.
#[derive(Clone)]
struct Shown {
    /// Unknown until the identity file has been read.
    id: Option<HostId>,
    code: Option<Code>,
    status: HostStatus,
    /// Counts the codes asked for by the game. What the server says about an earlier one is out of date.
    round: u64,
    /// Does the server know about new codes? `None` until it has answered.
    renews: Option<bool>,
    open: bool,
}

/// Lets only those through the TLS handshake who know the code: right after it iroh tells them our addresses.
struct Door {
    endpoint: Endpoint,
    relay_only: bool,
}

impl Door {
    fn alpn(&self, code: Option<Code>) -> Vec<u8> {
        code.map_or_else(alpn_for_nobody, |c| alpn(&self.endpoint.id(), self.relay_only, &c))
    }
}

struct State {
    shown: watch::Sender<Shown>,
    /// There while the endpoint is. Taken last.
    door: Mutex<Option<Door>>,
    renew: Notify,
    /// Taken before `shown` where both are needed.
    guests: Mutex<HashMap<usize, Seat>>,
}

impl State {
    fn new() -> State {
        let shown =
            Shown { id: None, code: None, status: HostStatus::Starting, round: 0, renews: None, open: true };
        State {
            shown: watch::Sender::new(shown),
            door: Mutex::default(),
            renew: Notify::new(),
            guests: Mutex::default(),
        }
    }
    fn guests(&self) -> MutexGuard<'_, HashMap<usize, Seat>> {
        self.guests.lock().unwrap_or_else(PoisonError::into_inner)
    }
    fn door(&self) -> MutexGuard<'_, Option<Door>> {
        self.door.lock().unwrap_or_else(PoisonError::into_inner)
    }
    /// The only way to change the code: nobody sees one that does not open the door, and the one before is void at
    /// once. Those who are inside stay.
    fn set_code(&self, shown: &mut Shown, code: Option<Code>) {
        if shown.code != code
            && let Some(door) = &*self.door()
        {
            door.endpoint.set_alpns(vec![door.alpn(code)]);
        }
        shown.code = code;
    }
    fn round(&self) -> u64 {
        self.shown.borrow().round
    }
    fn show(&self, status: HostStatus) {
        self.shown.send_modify(|s| s.status = status);
    }

    /// Reports how `run` ended, also if it panicked or never got to its end.
    async fn watch_over(self: Arc<Self>, run: impl Future<Output = Result<(), Error>>) {
        struct Last(Arc<State>, Error);
        impl Drop for Last {
            fn drop(&mut self) {
                self.0.show(HostStatus::Failed(self.1.clone()));
                let door = self.0.door().take();
                drop(door);
            }
        }
        let mut last = Last(self, Error::Local("hosting has stopped".into()));
        last.1 = match run.await {
            Ok(()) => Error::shut_down(),
            Err(e) => {
                tracing::warn!("cannot host: {e:?}");
                e
            }
        };
    }
}

/// Decides who may say hello. Who had the code once can still reach the host with the relay token they got, as often
/// as they like, but must not take the time or the place of others.
struct Porch<K = EndpointId> {
    /// Guests make a new key whenever they join, so nobody honest comes twice with the same one. Getting past
    /// the relay with yet another takes a token from the directory, for a valid code or a game of one's own.
    known: HashSet<K>,
    /// Those before. Forgotten when there are `KNOWN` new ones, so that all of them never come again at once.
    known_before: HashSet<K>,
    /// Gone when the guest has said hello or has left.
    waiting: VecDeque<Weak<CancellationToken>>,
}

impl<K: Eq + Hash> Porch<K> {
    fn new() -> Self {
        Porch { known: HashSet::new(), known_before: HashSet::new(), waiting: VecDeque::new() }
    }

    /// `None` for those who have had their chance. Otherwise it lasts until the token is cancelled.
    fn admit(&mut self, key: K) -> Option<Arc<CancellationToken>> {
        if self.known_before.contains(&key) || !self.known.insert(key) {
            return None;
        }
        if self.known.len() >= KNOWN {
            self.known_before = std::mem::take(&mut self.known);
        }
        self.waiting.retain(|w| w.strong_count() > 0);
        if self.waiting.len() >= WAITING
            && let Some(oldest) = self.waiting.pop_front().and_then(|w| w.upgrade())
        {
            oldest.cancel();
        }
        let chance = Arc::new(CancellationToken::new());
        self.waiting.push_back(Arc::downgrade(&chance));
        Some(chance)
    }
}

/// Ticks that a guest may be without a connection to the game server. Games connect right after joining, but
/// somebody with the command line tool has to start theirs first, or takes a break.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Patience {
    /// If the game is full and somebody else wants in.
    pub full: u32,
    /// In any case, for those who have never had one.
    pub first: u32,
}

impl Default for Patience {
    fn default() -> Self {
        Patience { full: 60, first: 300 }
    }
}

/// What a guest does with the place.
#[derive(Default)]
struct Usage {
    /// Connections to the game server.
    open: usize,
    ever: bool,
    /// Ticks without any.
    idle: u32,
}

impl Usage {
    fn begin(&mut self) {
        (self.open, self.ever, self.idle) = (self.open + 1, true, 0);
    }
    fn end(&mut self) {
        (self.open, self.idle) = (self.open - 1, 0);
    }
    fn tick(&mut self) {
        self.idle = if self.open > 0 { 0 } else { self.idle + 1 };
    }
    fn is_over(&self, patience: Patience) -> bool {
        !self.ever && self.idle >= patience.first
    }
    fn makes_room(&self, patience: Patience) -> bool {
        self.idle >= patience.full
    }
}

struct Seat {
    conn: Connection,
    usage: Usage,
    /// Datagrams that had come from the guest by the last tick, and ticks since there was a new one.
    heard: u64,
    quiet: u32,
}

impl Seat {
    fn new(conn: Connection) -> Seat {
        Seat { heard: conn.stats().udp_rx.datagrams, conn, usage: Usage::default(), quiet: 0 }
    }
    /// Once per `TICK`. Counted, not timed: when this computer has been asleep, nobody could be heard.
    fn tick(&mut self) {
        let heard = self.conn.stats().udp_rx.datagrams;
        self.quiet = if heard == self.heard { self.quiet + 1 } else { 0 };
        self.heard = heard;
        self.usage.tick();
    }
    fn let_go(&self) {
        tracing::info!("guest {} does not play and is let go", PeerId(self.conn.remote_id()));
        self.conn.close(VarInt::from_u32(bye::NOT_USED), b"");
    }
    fn quiet(&self) -> u32 {
        if self.conn.stats().udp_rx.datagrams == self.heard { self.quiet } else { 0 }
    }
}

/// When the game is full: what becomes of the newcomer.
#[derive(Debug, PartialEq)]
enum Full {
    /// Everybody is well.
    Really,
    /// Somebody may be gone. Soon we know.
    Wait,
    /// The one who has not been heard of for the longest is gone.
    MakeRoom,
}

impl Full {
    /// `quiet` is that of the quietest guest.
    fn judge(quiet: u32, waited: Duration) -> Full {
        match quiet {
            0..DOUBTFUL => Full::Really,
            GONE.. if waited >= LAST_CHANCE => Full::MakeRoom,
            _ => Full::Wait,
        }
    }
}

/// A connection of this guest to the game server, for as long as this value lives.
struct InUse(Arc<State>, usize);

impl InUse {
    fn new(state: Arc<State>, conn: &Connection) -> InUse {
        let id = conn.stable_id();
        if let Some(seat) = state.guests().get_mut(&id) {
            seat.usage.begin();
        }
        InUse(state, id)
    }
}

impl Drop for InUse {
    fn drop(&mut self) {
        // Once off the list, a guest does not get on it again.
        if let Some(seat) = self.0.guests().get_mut(&self.1) {
            seat.usage.end();
        }
    }
}

/// A guest on the list, for as long as this value lives.
struct Listed {
    state: Arc<State>,
    conn: Connection,
}

impl Drop for Listed {
    fn drop(&mut self) {
        self.state.guests().remove(&self.conn.stable_id());
        // If the connection has ended already, this changes nothing.
        self.conn.close(VarInt::from_u32(bye::CLOSED), b"");
    }
}

/// A game that is online. Dropping it takes the game offline.
pub struct Hosting {
    state: Arc<State>,
    peers: PeerTable,
    permanent: bool,
    stop: CancellationToken,
    _running: Arc<crate::Inner>,
}

impl Hosting {
    /// The code for friends, once there is one. It stays the same while this value lives, unless
    /// [`Hosting::new_code`] is called.
    pub fn code(&self) -> Option<Code> {
        self.state.shown.borrow().code.filter(|_| !self.stop.is_cancelled())
    }

    pub fn status(&self) -> HostStatus {
        match self.state.shown.borrow().status.clone() {
            failed @ HostStatus::Failed(_) => failed,
            // Whatever the task is still busy with.
            _ if self.stop.is_cancelled() => HostStatus::Failed(Error::shut_down()),
            status => status,
        }
    }

    /// The public key that guests see as [`crate::Joining::host_id`]. The same while this value lives, also after
    /// [`Hosting::new_code`], and with an identity file for good.
    ///
    /// It is there at once, and with an identity file as soon as that has been read. There is no code before.
    pub fn host_id(&self) -> Option<HostId> {
        self.state.shown.borrow().id
    }

    /// Everyone connected at the moment.
    pub fn peers(&self) -> Vec<Peer> {
        self.state.guests().values().map(|s| self.peers.describe(&s.conn)).collect()
    }

    /// Ends the connection of this guest, who is told so ([`Error::Kicked`]). False if there is no such guest.
    ///
    /// They can come back with the same code. To keep somebody out, call [`Hosting::new_code`] first and then this.
    pub fn kick(&self, guest: PeerId) -> bool {
        let mut guests = self.state.guests();
        let before = guests.len();
        guests.retain(|_, seat| {
            let stays = seat.conn.remote_id() != guest.0;
            if !stays {
                seat.conn.close(VarInt::from_u32(bye::KICKED), b"");
            }
            stays
        });
        guests.len() < before
    }

    /// Whether new guests may come in; they may at first. Those who are in play on either way, but cannot come
    /// back after losing their connection. The others are told [`Error::HostNotOpen`].
    pub fn set_open(&self, open: bool) {
        // With this lock nobody is halfway in.
        let _guests = self.state.guests();
        self.state.shown.send_modify(|s| s.open = open);
    }

    pub fn is_open(&self) -> bool {
        self.state.shown.borrow().open
    }

    /// Gets another code. From now on the old one lets nobody in; guests who are in play on.
    ///
    /// Until the new one is there, `code()` is `None` and `status()` is [`HostStatus::Starting`]. Fails at once,
    /// leaving the code as it is, for hosts with an identity file ([`Error::CodeIsPermanent`]), and if the
    /// lilypad server is older than 0.1.1 ([`Error::ServerTooOld`]). The server allows an address some 20 new
    /// codes at once, and then one every 10 seconds.
    pub fn new_code(&self) -> Result<(), Error> {
        if self.permanent {
            return Err(Error::CodeIsPermanent);
        }
        let _guests = self.state.guests();
        let renews = self.state.shown.borrow().renews;
        match (self.status(), renews) {
            (HostStatus::Failed(e), _) => return Err(e),
            (_, Some(false)) => return Err(Error::ServerTooOld),
            // There has not been one yet, so nobody can have it.
            (_, None) => return Ok(()),
            (_, Some(true)) => {}
        }
        self.state.shown.send_modify(|s| {
            self.state.set_code(s, None);
            (s.round, s.status) = (s.round + 1, HostStatus::Starting);
        });
        self.state.renew.notify_one();
        Ok(())
    }

    /// Waits until friends can join. Works in any async runtime.
    pub async fn online(&self) -> Result<Code, Error> {
        let mut shown = self.state.shown.subscribe();
        let settled = shown.wait_for(|s| matches!(s.status, HostStatus::Online | HostStatus::Failed(_)));
        // After `shut_down` there may be nobody left to say anything.
        let Some(settled) = self.stop.run_until_cancelled(settled).await else {
            return Err(Error::shut_down());
        };
        match settled.as_deref() {
            Ok(Shown { status: HostStatus::Failed(e), .. }) => Err(e.clone()),
            _ if self.stop.is_cancelled() => Err(Error::shut_down()),
            Ok(Shown { code: Some(code), .. }) => Ok(*code),
            _ => Err(Error::HostGone),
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
    pub patience: Patience,
    pub peers: PeerTable,
}

impl Host {
    pub fn start(self, running: Arc<crate::Inner>) -> Hosting {
        let state = Arc::new(State::new());
        let stop = running.stop.child_token();
        let (peers, permanent) = (self.peers.clone(), self.options.identity.is_some());
        // Without a file the key is there before this returns.
        let key = (!permanent).then(SecretKey::generate);
        state.shown.send_modify(|s| s.id = key.as_ref().map(|k| HostId(k.public())));
        let (s, token) = (state.clone(), stop.clone());
        running.spawn(async move { s.clone().watch_over(self.run(key, &s, token)).await });
        Hosting { state, peers, permanent, stop, _running: running }
    }

    async fn run(
        self,
        key: Option<SecretKey>,
        state: &Arc<State>,
        stop: CancellationToken,
    ) -> Result<(), Error> {
        let key = match (key, &self.options.identity) {
            (Some(key), _) => key,
            (None, Some(path)) => identity(path).map_err(|e| {
                Error::Local(format!("the identity file {} cannot be used: {e}", path.display()))
            })?,
            (None, None) => SecretKey::generate(),
        };
        state.shown.send_modify(|s| s.id = Some(HostId(key.public())));
        let retrying = |e: Error| {
            tracing::debug!("not online: {e:?}");
            state.show(HostStatus::Retrying(e));
        };
        let mut no_room = 0;
        let (round, first) = loop {
            let answer = tokio::select! {
                _ = stop.cancelled() => return Ok(()),
                answer = self.register(&key, state) => answer,
            };
            no_room = if is_no_room(&answer.1) { no_room + 1 } else { 0 };
            match answer.1 {
                Ok(first) => break (answer.0, first),
                Err(e @ (Error::Local(_) | Error::ServerNotTrusted)) => return Err(e),
                Err(e) => retrying(e),
            }
            tokio::select! {
                _ = stop.cancelled() => return Ok(()),
                _ = sleep(pause(no_room, false)) => {}
            }
        };

        let relay_only = self.options.relay_only;
        let (endpoint, mut link) = self.directory.endpoint(key.clone(), &first.relay, relay_only).await?;
        // No code has been shown yet, so the door is closed.
        *state.door() = Some(Door { endpoint: endpoint.clone(), relay_only });
        let mut relay = endpoint.home_relay_status();
        let connected = |relay: &[iroh::endpoint::RelayStatus]| relay.iter().any(|r| r.is_connected());
        let mut linked = connected(&relay.get());
        let mut registered: (u64, Result<Code, Error>) = (round, Ok(first.code));
        let mut renewed = Instant::now();
        // The relay does not take our token: it has expired, or the server has another key.
        let mut refused = link.is_refused(&relay.get());
        // From the directory since the relay is gone, and not tried yet. So there is at most one new way to the relay for
        // each answer, and none if the old token still does.
        let mut fresh = None;
        // When the server has last had us on its list, and with which round.
        let mut listed = (round, Instant::now());
        // Times in a row that it had no room.
        let mut no_room = 0;
        let mut next = tokio::time::Instant::now() + HEARTBEAT;
        let mut linked_by = Some(next);
        let host = Arc::new(self);
        let mut porch = Porch::new();
        // A request to the directory. Guests come and go meanwhile, however long it takes.
        let mut asking: Option<Pin<Box<dyn Future<Output = Answer> + Send + '_>>> = None;
        // What is being asked may be out of date before there is an answer.
        let mut ask_again = false;
        let mut guests = JoinSet::new();
        let cut = CancellationToken::new();
        let mut ticks = tokio::time::interval(TICK);
        ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

        loop {
            if refused && let Some(admission) = fresh.take() {
                refused = false;
                renewed = Instant::now();
                link.replace(&host.directory, &admission).await?;
            }
            match &registered.1 {
                // The game wants another one by now.
                Ok(_) if registered.0 != state.round() => {}
                Ok(code) if linked => {
                    state.shown.send_modify(|s| {
                        if s.round == registered.0 {
                            state.set_code(s, Some(*code));
                            s.status = HostStatus::Online;
                        }
                    });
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
                        refused = !linked && (refused || link.is_refused(&now));
                        if before && !linked {
                            // Perhaps the server has restarted, and forgotten us.
                            registered.1 = Err(Error::ServerUnreachable);
                            fresh = None;
                            (next, ask_again) = (tokio::time::Instant::now(), true);
                        }
                    }
                    Err(_) => return Err(Error::Local("the network endpoint stopped".into())),
                },
                _ = state.renew.notified() => {
                    no_room = 0;
                    (next, ask_again) = (tokio::time::Instant::now(), true);
                }
                _ = sleep_until(next), if asking.is_none() => {
                    ask_again = false;
                    asking = Some(Box::pin(host.register(&key, state)));
                }
                answer = async { asking.as_mut().expect("checked").await }, if asking.is_some() => {
                    asking = None;
                    no_room = if is_no_room(&answer.1) { no_room + 1 } else { 0 };
                    let known = listed.0 == state.round() && listed.1.elapsed() < FORGET;
                    let wait = if ask_again {
                        Duration::ZERO
                    } else if answer.1.is_ok() {
                        HEARTBEAT
                    } else {
                        pause(no_room, known)
                    };
                    next = tokio::time::Instant::now() + wait;
                    if let Ok(r) = &answer.1 {
                        listed = (answer.0, Instant::now());
                        link.learn(&r.relay);
                        // One that was asked for before the relay was gone may be as old as that.
                        fresh = (!linked && !ask_again).then(|| r.relay.clone());
                        if renewed.elapsed() > RENEW {
                            renewed = Instant::now();
                            link.renew(&host.directory, &r.relay).await;
                        }
                    }
                    registered = (answer.0, answer.1.map(|r| r.code));
                }
                Some(_) = guests.join_next() => {}
                _ = ticks.tick() => state.guests().retain(|_, seat| {
                    seat.tick();
                    let over = seat.usage.is_over(host.patience);
                    if over {
                        seat.let_go();
                    }
                    !over
                }),
                incoming = endpoint.accept() => {
                    let Some(incoming) = incoming else {
                        return Err(Error::Local("the network endpoint stopped".into()));
                    };
                    // Guests know no other way at first; direct ones are found once they are connected.
                    let IncomingAddr::Relay { endpoint_id, .. } = incoming.remote_addr() else {
                        incoming.ignore();
                        continue;
                    };
                    let Some(chance) = porch.admit(endpoint_id) else {
                        incoming.refuse();
                        continue;
                    };
                    let (host, state, cut) = (host.clone(), state.clone(), cut.clone());
                    guests.spawn(async move {
                        let hello = chance.run_until_cancelled(async {
                            let conn = incoming.await.ok()?;
                            let first = conn.accept_bi().await.ok()?;
                            host.welcome(conn, first, state).await
                        });
                        let guest = timeout(HELLO_TIME, hello).await.ok().flatten().flatten();
                        drop(chance);
                        if let Some(guest) = guest {
                            host.serve(&guest, &cut).await;
                        }
                    });
                }
            }
        }

        drop(asking);
        // The guests come first; the directory forgets the host by itself if it does not answer.
        let unlist = timeout(DRAIN, host.directory.close(&key));
        let dismiss = async {
            let _ = timeout(DRAIN, host.drained(state)).await;
            cut.cancel();
            for seat in state.guests().values() {
                seat.conn.close(VarInt::from_u32(bye::CLOSED), b"");
            }
            guests.shutdown().await;
            close(&endpoint).await;
        };
        let _ = tokio::join!(unlist, dismiss);
        Ok(())
    }

    async fn register(&self, key: &SecretKey, state: &State) -> Answer {
        let round = state.round();
        let keep = self.options.identity.is_some();
        let relay_only = self.options.relay_only;
        let answer = self.directory.register(key, &self.game, &self.version, keep, round, relay_only).await;
        if let Ok(r) = &answer {
            state.shown.send_modify(|s| s.renews = Some(r.renews));
        }
        (round, answer.map_err(|e| refused(e, round, relay_only)))
    }

    /// Checks a new guest and answers. If they may stay, they are on the list then.
    async fn welcome(
        &self,
        conn: Connection,
        (mut send, mut recv): (SendStream, RecvStream),
        state: Arc<State>,
    ) -> Option<Listed> {
        let hello = recv.read_to_end(1024).await.ok();
        let hello = hello.and_then(|h| serde_json::from_slice::<Hello>(&h).ok());
        let came = tokio::time::Instant::now();
        // `None`: ask again soon.
        let enter = || {
            let hello = hello.as_ref().ok_or(Some(bye::NONSENSE))?;
            // Held until they are on the list, so that a change of code or doors counts at once.
            let mut guests = state.guests();
            let shown = state.shown.borrow();
            if hello.game != self.game {
                return Err(Some(bye::GAME));
            } else if Some(hello.code) != shown.code {
                return Err(Some(bye::CODE));
            } else if hello.version != self.version {
                return Err(Some(bye::VERSION));
            } else if !shown.open {
                return Err(Some(bye::NOT_NOW));
            } else if guests.len() >= self.options.max_guests {
                let idlest = guests.iter().max_by_key(|(_, seat)| seat.usage.idle);
                let idle = idlest.filter(|(_, seat)| seat.usage.makes_room(self.patience)).map(|(id, _)| *id);
                let quietest = guests.iter().map(|(id, seat)| (seat.quiet(), *id)).max();
                let (quiet, id) = quietest.ok_or(Some(bye::FULL))?;
                if let Some(seat) = idle.and_then(|id| guests.remove(&id)) {
                    seat.let_go();
                } else {
                    match Full::judge(quiet, came.elapsed()) {
                        Full::Really => return Err(Some(bye::FULL)),
                        Full::Wait => return Err(None),
                        Full::MakeRoom => {
                            if let Some(seat) = guests.remove(&id) {
                                tracing::info!("guest {} has been lost", PeerId(seat.conn.remote_id()));
                                seat.conn.close(VarInt::from_u32(bye::CLOSED), b"");
                            }
                        }
                    }
                }
            }
            guests.insert(conn.stable_id(), Seat::new(conn.clone()));
            Ok(())
        };
        while let Err(refused) = enter() {
            if let Some(code) = refused {
                let reason = if code == bye::VERSION { &*self.version } else { "" };
                conn.close(VarInt::from_u32(code), reason.as_bytes());
                return None;
            }
            tokio::select! {
                _ = conn.closed() => return None,
                _ = sleep(TICK / 4) => {}
            }
        }
        // Whatever goes wrong from here on, this takes them off the list again.
        let guest = Listed { state, conn };
        send.write_all(b"1").await.ok()?;
        let _ = send.finish();
        tracing::info!("guest {} joined", PeerId(guest.conn.remote_id()));
        Some(guest)
    }

    /// Connects a guest's streams to the game server until the guest is gone.
    async fn serve(self: &Arc<Self>, guest: &Listed, cut: &CancellationToken) {
        let conn = &guest.conn;
        let mut tunnels = JoinSet::new();
        let mut paid_until = Instant::now();
        loop {
            let (send, recv) = tokio::select! {
                _ = cut.cancelled() => break,
                Some(_) = tunnels.join_next() => continue,
                stream = conn.accept_bi() => match stream {
                    Ok(stream) => stream,
                    Err(e) => {
                        tracing::info!("guest {} left: {e}", PeerId(conn.remote_id()));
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
            let (host, conn, state) = (self.clone(), conn.clone(), guest.state.clone());
            tunnels.spawn(async move { host.tunnel(conn, state, send, recv).await });
        }
        // Streams still deliver what they have when the guest has left. Not if we are the one to leave.
        let _ =
            timeout(DRAIN, cut.run_until_cancelled(async { while tunnels.join_next().await.is_some() {} }))
                .await;
    }

    async fn tunnel(&self, conn: Connection, state: Arc<State>, mut send: SendStream, mut recv: RecvStream) {
        // Sent by the guest only to announce the stream.
        if recv.read_exact(&mut [0]).await.is_err() {
            return;
        }
        // From here on the game server has its own say about who may stay.
        let _in_use = InUse::new(state, &conn);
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
            let forget = Forget(&self.peers, from);
            Ok((socket.connect(self.target).await?, forget))
        };
        match attempt.await as io::Result<(TcpStream, Forget)> {
            Ok((tcp, _forget)) => {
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

fn is_no_room<T>(answer: &Result<T, Error>) -> bool {
    matches!(answer, Err(Error::TooManyAttempts | Error::ServerFull))
}

/// Until the next attempt, after so many in a row for which there was no room. Not to the second: hosts at the same
/// address would all come at the same time.
fn pause(no_room: u32, listed: bool) -> Duration {
    let Some(doublings) = no_room.checked_sub(1) else { return RETRY };
    let most = if listed { RETRY_AT_MOST_LISTED } else { RETRY_AT_MOST };
    let longest = (RETRY * 2u32.pow(doublings.min(10))).min(most);
    let part = SecretKey::generate().to_bytes()[0];
    longest.mul_f64(0.75 + f64::from(part) / 1024.0)
}

/// Older servers take what they do not know for a wrong signature.
fn refused(e: Error, round: u64, relay_only: bool) -> Error {
    match e {
        Error::Local(_) if relay_only => Error::ServerCannotHide,
        // It knew that before, so it has been replaced by an older one.
        Error::Local(_) if round > 0 => Error::ServerTooOld,
        e => e,
    }
}

pub(crate) async fn close(endpoint: &Endpoint) {
    let _ = timeout(Duration::from_secs(1), endpoint.close()).await;
}

/// The key in this file, or a new one. The file is there with all of its content or not at all, and what is there
/// is never replaced.
pub fn identity(path: &Path) -> io::Result<SecretKey> {
    if let Some(key) = read_key(path)? {
        return Ok(key);
    }
    match new_identity(path) {
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => read_key(path)?.ok_or(e),
        new => new,
    }
}

/// A new key in a new file. Fails with `AlreadyExists` if there is one.
pub fn new_identity(path: &Path) -> io::Result<SecretKey> {
    let dir = path.parent().filter(|d| !d.as_os_str().is_empty()).unwrap_or(Path::new("."));
    fs::create_dir_all(dir)?;
    let key = SecretKey::generate();
    let draft = dir.join(format!(".lilypad-{}.new", key.public().fmt_short()));
    let written = write_key(&key, &draft).and_then(|()| {
        // Unlike renaming, this fails if somebody else was quicker.
        fs::hard_link(&draft, path).or_else(|e| match e.kind() {
            io::ErrorKind::AlreadyExists => Err(e),
            _ if path.try_exists()? => Err(io::ErrorKind::AlreadyExists.into()),
            // A file system without hard links.
            _ => fs::rename(&draft, path),
        })
    });
    let _ = fs::remove_file(&draft);
    written?;
    #[cfg(unix)]
    let _ = fs::File::open(dir).and_then(|d| d.sync_all());
    Ok(key)
}

fn read_key(path: &Path) -> io::Result<Option<SecretKey>> {
    match fs::read_to_string(path) {
        Ok(text) => text.trim().parse().map(Some).map_err(|_| io::Error::other("it does not contain a key")),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

fn write_key(key: &SecretKey, path: &Path) -> io::Result<()> {
    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let mut file = options.open(path)?;
    io::Write::write_all(&mut file, data_encoding::HEXLOWER.encode(&key.to_bytes()).as_bytes())?;
    file.sync_all()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_panic_is_not_kept_quiet() {
        let state = Arc::new(State::new());
        let failed = || matches!(state.shown.borrow().status, HostStatus::Failed(_));
        assert!(!failed());
        assert!(tokio::spawn(state.clone().watch_over(async { panic!("on purpose") })).await.is_err());
        assert!(failed());

        // Nor the end of the runtime.
        let state = Arc::new(State::new());
        let task = tokio::spawn(state.clone().watch_over(std::future::pending()));
        tokio::task::yield_now().await;
        task.abort();
        assert!(task.await.is_err());
        assert!(matches!(state.shown.borrow().status, HostStatus::Failed(_)));
    }

    #[test]
    fn old_servers_are_named_as_the_reason() {
        let local = || Error::Local("refused".into());
        assert_eq!(refused(local(), 0, true), Error::ServerCannotHide);
        assert_eq!(refused(local(), 1, true), Error::ServerCannotHide);
        assert_eq!(refused(local(), 1, false), Error::ServerTooOld);
        assert_eq!(refused(local(), 0, false), local());
        assert_eq!(refused(Error::ServerFull, 1, true), Error::ServerFull);
    }

    #[test]
    fn a_full_server_is_asked_less_often() {
        assert!(!is_no_room(&Err::<(), _>(Error::ServerUnreachable)) && !is_no_room(&Ok(())));
        assert!(is_no_room(&Err::<(), _>(Error::ServerFull)));
        assert_eq!((pause(0, false), pause(0, true)), (RETRY, RETRY));
        let within = |n, listed, most: u64| {
            let most = Duration::from_secs(most);
            (0..100).all(|_| (most * 3 / 4..=most).contains(&pause(n, listed)))
        };
        assert!(within(1, false, 3) && within(2, false, 6) && within(4, false, 24));
        assert!(within(6, false, 60) && within(u32::MAX, false, 60));
        assert!(within(1, true, 3) && within(4, true, 15) && within(u32::MAX, true, 15));
        // Several attempts before the server forgets it.
        assert!(HEARTBEAT + RETRY_AT_MOST_LISTED * 3 < FORGET);
    }

    #[test]
    fn who_is_quiet_is_not_gone_yet() {
        let wait = |s| Duration::from_secs(s);
        // Keep-alives come every 5 seconds, so this is the rule for somebody who does nothing.
        assert!((0..=6).all(|quiet| Full::judge(quiet, wait(60)) == Full::Really));
        assert!((7..=11).all(|quiet| Full::judge(quiet, wait(60)) == Full::Wait));
        assert_eq!(Full::judge(100, wait(0)), Full::Wait, "everybody has a last chance");
        assert_eq!(Full::judge(12, wait(5)), Full::MakeRoom);
        // It is decided before the newcomer's time is up.
        let longest = TICK * (GONE - DOUBTFUL).max(LAST_CHANCE.as_secs() as u32);
        assert!(longest + wait(3) < HELLO_TIME);
    }

    #[test]
    fn who_does_not_play_has_to_go() {
        let patience = Patience::default();
        let after = |ticks: u32, usage: &mut Usage| (0..ticks).for_each(|_| usage.tick());
        let mut new = Usage::default();
        after(59, &mut new);
        assert!(!new.makes_room(patience));
        after(240, &mut new);
        assert!(new.makes_room(patience) && !new.is_over(patience), "299 seconds");
        // Slow, but there.
        new.begin();
        assert!(!new.makes_room(patience));
        new.begin();
        new.end();
        after(100_000, &mut new);
        assert!(!new.makes_room(patience) && !new.is_over(patience), "one is open");
        new.end();
        after(100_000, &mut new);
        assert!(new.makes_room(patience) && !new.is_over(patience), "a long break, if nobody minds");
        let mut never = Usage::default();
        after(300, &mut never);
        assert!(never.is_over(patience));
    }

    #[test]
    fn the_porch_is_for_newcomers() {
        let mut porch = Porch::new();
        let key = || SecretKey::generate().public();
        let first = key();
        let silent: Vec<_> = std::iter::once(first)
            .chain(std::iter::repeat_with(key))
            .take(WAITING)
            .map(|k| porch.admit(k).unwrap())
            .collect();
        assert!(porch.admit(first).is_none(), "once is enough");
        assert!(silent.iter().all(|c| !c.is_cancelled()));
        let next = porch.admit(key()).unwrap();
        assert!(silent[0].is_cancelled() && !silent[1].is_cancelled());
        // Those who have said hello make room.
        drop(silent);
        let more: Vec<_> = (1..WAITING).map(|_| porch.admit(key()).unwrap()).collect();
        assert!(!next.is_cancelled() && more.iter().all(|c| !c.is_cancelled()));
        assert!(porch.admit(first).is_none());
    }

    #[test]
    fn the_porch_remembers_many() {
        // Making real keys takes too long.
        let mut porch = Porch::new();
        for n in 0..KNOWN * 5 / 2 {
            assert!(porch.admit(n).is_some(), "{n}");
            assert!(porch.known.len() + porch.known_before.len() <= 2 * KNOWN);
            // However full it is, the last ones are known.
            assert!(porch.admit((n + 1).saturating_sub(KNOWN)).is_none(), "{n}");
        }
        assert!(porch.admit(0).is_some(), "a long time ago");
    }

    #[tokio::test]
    async fn new_codes_are_refused_at_once() {
        let server = crate::ServerAddr { host: "127.0.0.1".into(), port: 1, pins: vec![[1; 32]] };
        let config = crate::Config { server, game: "a".into(), version: "1".into() };
        let lily = crate::Lilypad::new(config).unwrap();
        let target = (Ipv4Addr::LOCALHOST, 1).into();
        let hosting = lily.host(target, HostOptions::default());
        assert_eq!(hosting.new_code(), Ok(()), "nobody has seen one yet");
        // As if a server of the first version had answered.
        hosting.state.shown.send_modify(|s| s.renews = Some(false));
        assert_eq!(hosting.new_code(), Err(Error::ServerTooOld));
        assert_eq!(hosting.state.round(), 0);
        let identity = std::env::temp_dir().join(format!("lilypad-permanent-{}", std::process::id()));
        let hosting =
            lily.host(target, HostOptions { identity: Some(identity.clone()), ..Default::default() });
        assert_eq!(hosting.new_code(), Err(Error::CodeIsPermanent));
        drop(hosting);
        lily.shut_down(Duration::from_secs(20));
        let _ = fs::remove_file(identity);
    }

    #[test]
    fn everybody_gets_the_same_identity() {
        let dir = std::env::temp_dir().join(format!("lilypad-identity-{}", std::process::id()));
        let path = dir.join("deep/id");
        let keys: Vec<_> = std::thread::scope(|s| {
            let tasks: Vec<_> = (0..16).map(|_| s.spawn(|| identity(&path).unwrap().to_bytes())).collect();
            tasks.into_iter().map(|t| t.join().unwrap()).collect()
        });
        assert!(keys.iter().all(|k| *k == keys[0]));
        assert_eq!(identity(&path).unwrap().to_bytes(), keys[0]);
        assert_eq!(new_identity(&path).unwrap_err().kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(fs::read_dir(dir.join("deep")).unwrap().count(), 1, "no drafts left");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
        }
        fs::write(&path, "junk").unwrap();
        assert!(identity(&path).is_err());
        assert_eq!(fs::read_to_string(&path).unwrap(), "junk", "left alone");
        fs::remove_dir_all(dir).unwrap();
    }
}
