//! Who is behind a connection that seems to come from this computer.

use crate::Error;
use iroh::{EndpointId, endpoint::Connection};
use std::{
    collections::HashMap,
    fmt,
    hash::{BuildHasher, RandomState},
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
    str::FromStr,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    time::{Duration, Instant},
};

/// Addresses are remembered this long after the connection ended, in case the game is slow to accept it. If the
/// player at this computer happens to get the same port in the meantime, they count as a guest: better that way
/// round than the other.
const REMEMBER: Duration = Duration::from_secs(600);

/// A guest's key. Stays the same for as long as the guest's session; a new session has a new one.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct PeerId(pub(crate) EndpointId);

impl fmt::Display for PeerId {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        self.0.fmt_short().fmt(f)
    }
}
impl fmt::Debug for PeerId {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        write!(f, "PeerId({self})")
    }
}

/// A host's public key: 64 hex digits as text, 32 bytes for signing.
///
/// Whoever is at the other end of a [`crate::Joining`] has proven to own it, so both sides can compare it to rule
/// out somebody in between who passes everything on, be it another player or the lilypad server. A host
/// without an identity file has a new one each time it goes online; [`crate::Hosting::new_code`] does not change it.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct HostId(pub(crate) EndpointId);

impl HostId {
    pub fn as_bytes(&self) -> &[u8; 32] {
        self.0.as_bytes()
    }
    pub fn from_bytes(bytes: &[u8; 32]) -> Result<HostId, Error> {
        EndpointId::from_bytes(bytes).map(HostId).map_err(|_| Error::Local("not the key of a host".into()))
    }
}

impl fmt::Display for HostId {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        self.0.fmt(f)
    }
}
impl fmt::Debug for HostId {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        write!(f, "HostId({self})")
    }
}
impl FromStr for HostId {
    type Err = Error;
    fn from_str(s: &str) -> Result<HostId, Error> {
        s.trim().parse().map(HostId).map_err(|_| Error::Local("not the key of a host".into()))
    }
}

/// How the packets travel at the moment. Sessions start relayed and usually become direct within a second or two.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Route {
    Direct,
    Relayed,
}

/// A guest, as of the moment of asking.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Peer {
    pub id: PeerId,
    pub route: Route,
    /// Round trip between the two computers.
    pub ping: Duration,
    stand_in: IpAddr,
}

impl Peer {
    /// An address to use for limits per address. It stays the same while the guest is connected, and is never
    /// loopback, private or real: it is from the documentation range 2001:db8::/32, with a /64 for every guest.
    /// Guests cannot choose or work out theirs or another's.
    pub fn stand_in_ip(&self) -> IpAddr {
        self.stand_in
    }
}

pub(crate) fn route(conn: &Connection) -> (Route, Duration) {
    let paths = conn.paths();
    let path = paths.iter().find(|p| p.is_selected()).or_else(|| paths.iter().next());
    path.map_or((Route::Relayed, Duration::ZERO), |p| {
        (if p.is_relay() { Route::Relayed } else { Route::Direct }, p.rtt())
    })
}

enum Entry {
    Open(Connection),
    Ended(Peer, Instant),
}

/// Tells guests from the player at this computer.
///
/// Guests' connections reach the game server from 127.0.0.1. Ask here, with the address that `accept` returned,
/// before trusting a loopback address or counting by address. Cheap to clone, usable from any thread; an empty
/// one (`PeerTable::default()`) knows nobody.
#[derive(Clone, Default)]
pub struct PeerTable(Arc<Table>);

#[derive(Default)]
struct Table {
    /// By the address the game sees. The unspecified address stands for any.
    all: Mutex<HashMap<SocketAddr, Entry>>,
    /// Random for every table.
    secret: RandomState,
}

impl PeerTable {
    fn lock(&self) -> MutexGuard<'_, HashMap<SocketAddr, Entry>> {
        self.0.all.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(crate) fn describe(&self, conn: &Connection) -> Peer {
        let (route, ping) = route(conn);
        let id = PeerId(conn.remote_id());
        Peer { id, route, ping, stand_in: self.stand_in(&id) }
    }

    fn stand_in(&self, id: &PeerId) -> IpAddr {
        let word = self.0.secret.hash_one(id);
        let part = |shift: u32| (word >> shift) as u16;
        Ipv6Addr::new(0x2001, 0xdb8, part(48), part(32), part(16), part(0), 0, 1).into()
    }

    /// The guest behind this connection, or `None` if it really comes from this address.
    pub fn get(&self, from: SocketAddr) -> Option<Peer> {
        let from = SocketAddr::new(from.ip().to_canonical(), from.port());
        let any = SocketAddr::new(
            if from.is_ipv4() { Ipv4Addr::UNSPECIFIED.into() } else { Ipv6Addr::UNSPECIFIED.into() },
            from.port(),
        );
        let all = self.lock();
        all.get(&from).or_else(|| all.get(&any)).map(|e| match e {
            Entry::Open(conn) => self.describe(conn),
            Entry::Ended(peer, _) => *peer,
        })
    }

    /// For a listener that only Lilypad connects to: [`Peer::stand_in_ip`], and for connections nobody knows the
    /// same kind of address, shared by all of them. Never loopback, whatever goes wrong. Prefer this.
    pub fn guest_ip(&self, from: SocketAddr) -> IpAddr {
        const NOBODY: IpAddr = IpAddr::V6(Ipv6Addr::new(0x2001, 0xdb8, 0, 0, 0, 0, 0, 2));
        self.get(from).map_or(NOBODY, |p| p.stand_in_ip())
    }

    /// For a listener that players at this computer use as well: `from` itself, or [`Peer::stand_in_ip`] for
    /// guests. Whoever is not known counts as local here, so it has to be the table of the right [`crate::Lilypad`].
    pub fn ip(&self, from: SocketAddr) -> IpAddr {
        self.get(from).map_or(from.ip(), |p| p.stand_in_ip())
    }

    pub(crate) fn insert(&self, from: SocketAddr, conn: Connection) {
        let mut all = self.lock();
        all.retain(|_, e| !matches!(e, Entry::Ended(_, at) if at.elapsed() > REMEMBER));
        all.insert(from, Entry::Open(conn));
    }

    pub(crate) fn any_open(&self, which: impl Fn(&Connection) -> bool) -> bool {
        self.lock().values().any(|e| matches!(e, Entry::Open(conn) if which(conn)))
    }

    pub(crate) fn ended(&self, from: SocketAddr) {
        if let Some(e) = self.lock().get_mut(&from)
            && let Entry::Open(conn) = e
        {
            *e = Entry::Ended(self.describe(conn), Instant::now());
        }
    }
}

impl fmt::Debug for PeerTable {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        write!(f, "PeerTable({})", self.lock().len())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use iroh::SecretKey;
    use std::collections::HashSet;

    #[test]
    fn host_ids_as_text_and_bytes() {
        let id = HostId(SecretKey::from_bytes(&[1; 32]).public());
        let text = id.to_string();
        assert!(text.len() == 64 && text.bytes().all(|b| b.is_ascii_hexdigit()));
        assert_eq!(text.parse(), Ok(id));
        assert_eq!(HostId::from_bytes(id.as_bytes()), Ok(id));
        assert!("7K3M-QX9D".parse::<HostId>().is_err());
        // Not a point on the curve.
        assert!(HostId::from_bytes(&[2; 32]).is_err());
    }

    #[test]
    fn stand_ins_are_distinct_unpredictable_and_never_local() {
        let (table, other) = (PeerTable::default(), PeerTable::default());
        let ids: Vec<_> = (0..500).map(|_| PeerId(SecretKey::generate().public())).collect();
        let mut networks = HashSet::new();
        for id in &ids {
            let ip = table.stand_in(id);
            assert_eq!(ip, table.stand_in(id));
            // Not a function of the key: no guest can look for a key with a certain address.
            assert_ne!(ip, other.stand_in(id));
            let IpAddr::V6(v6) = ip else { panic!("{ip}") };
            assert_eq!(v6.segments()[..2], [0x2001, 0xdb8]);
            assert!(!v6.is_loopback() && !v6.is_unspecified() && !v6.is_unique_local());
            assert!(!v6.is_unicast_link_local() && ip.to_canonical().is_ipv6());
            networks.insert(v6.segments()[..4].to_vec());
        }
        assert_eq!(networks.len(), ids.len());
        let unknown = table.guest_ip("127.0.0.1:5000".parse().unwrap());
        assert!(!unknown.is_loopback() && unknown.to_canonical().is_ipv6());
    }
}
