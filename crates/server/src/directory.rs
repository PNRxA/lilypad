//! Which code leads to which host.
//!
//! Codes are a keyed hash of the host's key, with a secret that only this server has: nobody can compute the
//! code of a key without asking, and asking is limited. After a restart hosts report back and get the same
//! codes. Those of permanent hosts are written down, so that they stay theirs while they are offline.

use crate::limits::{Meter, PER_NETWORK, Rate, customer, lock, network};
use iroh::{EndpointId, SecretKey};
use lilypad::{Code, wire::*};
use std::{
    collections::HashMap,
    fs, io,
    net::IpAddr,
    path::{Path, PathBuf},
    sync::Mutex,
    time::{Duration, Instant},
};

/// Difference between clocks, and age, that a signed request may have.
const CLOCK_SKEW: u64 = 120;
/// How long an endpoint may (re)connect to the relay without asking again. Hosts ask every hour.
const TOKEN_TIME: u64 = 48 * 3600;

#[derive(Clone, Debug)]
pub struct Limits {
    /// Hosts in total and per address. A network may have a few times as many.
    pub hosts: usize,
    pub hosts_per_ip: usize,
    /// New hosts per address.
    pub new_hosts: Rate,
    /// Requests of any kind per address, status included.
    pub requests: Rate,
    /// Codes that lead nowhere, per address and for everyone together.
    pub misses: Rate,
    pub all_misses: Rate,
    /// Networks that have missed this recently have to wait while `all_misses` is used up.
    pub calm: Duration,
    /// Successful joins per address and per network: each gives out a token for the relay.
    pub joins: Rate,
    pub network_joins: Rate,
}

impl Default for Limits {
    fn default() -> Self {
        let rate = |burst, ms| Rate { burst, every: Duration::from_millis(ms) };
        Limits {
            hosts: 2000,
            hosts_per_ip: 20,
            new_hosts: rate(20, 10_000),
            requests: rate(120, 250),
            misses: rate(10, 6_000),
            all_misses: rate(2000, 10),
            calm: Duration::from_secs(60),
            joins: rate(30, 2_000),
            network_joins: rate(120, 500),
        }
    }
}

/// Codes held for permanent hosts at a time. When there are more, those unused for the longest make room, but
/// not before this many days. Without a free place a host still gets its code, only not held.
const KEPT: usize = 10_000;
const KEPT_DAYS: u64 = 60;

fn today() -> u64 {
    unix_time() / 86_400
}

#[derive(Default)]
struct Kept {
    /// With the day it was last online.
    codes: HashMap<Code, (EndpointId, u64)>,
    changed: bool,
}

struct Host {
    id: EndpointId,
    game: String,
    version: String,
    round: u64,
    /// Told by the host with every registration, so it is known again when the host is.
    relay_only: bool,
    ip: IpAddr,
    seen: Instant,
}

pub struct Directory {
    codes: [u8; 32],
    tokens: [u8; 32],
    limits: Limits,
    hosts: Mutex<HashMap<Code, Host>>,
    kept: Mutex<Kept>,
    file: Option<PathBuf>,
    requests: Meter,
    new_hosts: Meter,
    misses: Meter,
    all_misses: Meter,
    network_misses: Meter,
    joins: Meter,
    network_joins: Meter,
    udp: (u16, EndpointId),
}

/// Stands for everyone in a meter for all.
const EVERYONE: IpAddr = IpAddr::V4(std::net::Ipv4Addr::UNSPECIFIED);

impl Directory {
    pub fn new(
        key: &SecretKey,
        limits: Limits,
        udp_port: u16,
        file: Option<PathBuf>,
    ) -> io::Result<Directory> {
        let codes = file.as_deref().map_or(Ok(HashMap::new()), read)?;
        Ok(Directory {
            codes: blake3::derive_key("lilypad 2026 join codes", &key.to_bytes()),
            tokens: blake3::derive_key("lilypad 2026 relay tokens", &key.to_bytes()),
            hosts: Mutex::default(),
            requests: Meter::new(limits.requests),
            new_hosts: Meter::new(limits.new_hosts),
            misses: Meter::new(limits.misses),
            all_misses: Meter::new(limits.all_misses),
            network_misses: Meter::new(Rate { burst: 1, every: limits.calm }),
            joins: Meter::new(limits.joins),
            network_joins: Meter::new(limits.network_joins),
            udp: (udp_port, key.public()),
            limits,
            kept: Mutex::new(Kept { codes, changed: false }),
            file,
        })
    }

    /// Writes down which codes are held, if that has changed.
    pub fn save(&self) -> io::Result<()> {
        let Some(file) = &self.file else { return Ok(()) };
        let text: String = {
            let mut kept = lock(&self.kept);
            if !std::mem::take(&mut kept.changed) {
                return Ok(());
            }
            kept.codes.iter().map(|(code, (id, day))| format!("{code} {id} {day}\n")).collect()
        };
        let new = file.with_extension("new");
        let written = fs::write(&new, text).and_then(|()| fs::rename(&new, file));
        if written.is_err() {
            lock(&self.kept).changed = true;
        }
        written
    }

    /// Holds this code for this host from now on.
    fn keep(&self, code: Code, id: EndpointId) {
        let mut kept = lock(&self.kept);
        let today = today();
        if kept.codes.len() >= KEPT && !kept.codes.contains_key(&code) {
            let oldest = kept.codes.iter().map(|(c, (_, day))| (*day, *c)).min_by_key(|(day, _)| *day);
            match oldest {
                Some((day, c)) if day + KEPT_DAYS < today => drop(kept.codes.remove(&c)),
                _ => return,
            }
        }
        kept.changed |= kept.codes.insert(code, (id, today)) != Some((id, today));
    }

    pub fn may_ask(&self, ip: IpAddr) -> bool {
        self.requests.take(ip)
    }

    pub fn count(&self) -> usize {
        lock(&self.hosts).len()
    }

    pub fn is_full(&self) -> bool {
        self.count() >= self.limits.hosts
    }

    /// Forgets hosts that have not been heard from.
    pub fn sweep(&self) {
        lock(&self.hosts).retain(|_, h| h.seen.elapsed() < FORGET);
    }

    fn timely(time: u64) -> Result<(), Refusal> {
        let now = unix_time();
        if now.abs_diff(time) <= CLOCK_SKEW { Ok(()) } else { Err(Refusal::Clock { now }) }
    }

    /// The nth choice of code for this host. Beyond the first only if two hosts happen to share it.
    /// `round` is for hosts that asked for another one.
    fn code(&self, id: &EndpointId, game: &str, round: u64, nth: u8) -> Code {
        let mut hash = blake3::Hasher::new_keyed(&self.codes);
        hash.update(id.as_bytes()).update(&[nth]).update(game.as_bytes());
        if round > 0 {
            // No game has this in its name.
            hash.update(b"\n").update(&round.to_be_bytes());
        }
        Code::from_hash(hash.finalize().as_bytes())
    }

    /// May one more host be from there, besides this one?
    fn has_room(&self, hosts: &HashMap<Code, Host>, ip: IpAddr, except: Option<Code>) -> bool {
        let others = || hosts.iter().filter(|(c, _)| Some(**c) != except).map(|(_, h)| h.ip);
        let each = self.limits.hosts_per_ip;
        others().filter(|other| *other == ip).count() < each
            && others().filter(|other| network(*other) == network(ip)).count()
                < each.saturating_mul(PER_NETWORK)
    }

    pub fn register(&self, r: Register, ip: IpAddr) -> Result<Registered, Refusal> {
        let odd = !valid_game(&r.game) || !valid_version(&r.version) || (r.keep && r.round > 0);
        if odd || !r.is_genuine() {
            return Err(Refusal::Invalid);
        }
        Self::timely(r.time)?;
        let ip = customer(ip);
        let answer = |code| Ok(Registered { code, relay: self.admit(r.host), renews: true });
        let mut hosts = lock(&self.hosts);
        let known = hosts.iter().find(|(_, h)| h.id == r.host && h.game == r.game).map(|(code, _)| *code);
        let moves = known.is_some_and(|code| self.has_room(&hosts, ip, Some(code)));
        if let Some((code, h)) = known.and_then(|code| Some((code, hosts.get_mut(&code)?))) {
            if h.round == r.round {
                (h.version, h.seen) = (r.version, Instant::now());
                // Where there is no room for it, it still counts at its old address, or moving would be a way
                // around the limit. That is no reason to take a game offline.
                if moves {
                    h.ip = ip;
                }
                h.relay_only = r.relay_only;
                if r.keep {
                    self.keep(code, r.host);
                }
                return answer(code);
            }
            if h.round > r.round {
                // Has been on its way for a while.
                return Err(Refusal::Invalid);
            }
            // The old code is void, whatever becomes of the new one.
            hosts.remove(&code);
        }
        if !self.has_room(&hosts, ip, None) || !self.new_hosts.take(ip) {
            return Err(Refusal::TooMany);
        }
        if hosts.len() >= self.limits.hosts {
            return Err(Refusal::Full);
        }
        for nth in 0..4 {
            let code = self.code(&r.host, &r.game, r.round, nth);
            // Whoever has a code keeps it, online or not. The newcomer gets another one.
            let reserved = lock(&self.kept).codes.get(&code).is_some_and(|(id, _)| *id != r.host);
            if reserved || hosts.contains_key(&code) {
                continue;
            }
            tracing::info!(game = r.game, hosts = hosts.len() + 1, "host {} is online", r.host.fmt_short());
            let (id, game, version, round) = (r.host, r.game, r.version, r.round);
            let (relay_only, seen) = (r.relay_only, Instant::now());
            hosts.insert(code, Host { id, game, version, round, relay_only, ip, seen });
            if r.keep {
                self.keep(code, r.host);
            }
            return answer(code);
        }
        Err(Refusal::Full)
    }

    pub fn close(&self, c: Close) -> Result<(), Refusal> {
        if !c.is_genuine() {
            return Err(Refusal::Invalid);
        }
        Self::timely(c.time)?;
        let mut hosts = lock(&self.hosts);
        hosts.retain(|_, h| h.id != c.host);
        tracing::info!(hosts = hosts.len(), "host {} closed", c.host.fmt_short());
        Ok(())
    }

    /// Guesses are what is limited here, so a miss of any kind costs. While many addresses guess, only those
    /// whose network has not are heard: right codes keep working for people who have nothing to do with it.
    ///
    /// Right codes have an allowance of their own, or one of them would be good for any number of tokens. All
    /// allowances are looked at before the code is, so the answer tells nothing about it when one is used up.
    pub fn join(&self, j: Join, ip: IpAddr) -> Result<Found, Refusal> {
        // Also keeps requests at the same time from sharing what is left.
        let hosts = lock(&self.hosts);
        let calm = || self.all_misses.allows(EVERYONE) || self.network_misses.is_untouched(network(ip));
        let may_join = self.joins.allows(ip) && self.network_joins.allows(network(ip));
        if !self.misses.allows(ip) || !calm() || !may_join {
            return Err(Refusal::TooMany);
        }
        let found = match hosts.get(&j.code) {
            Some(h) if h.seen.elapsed() >= FORGET => Err(Refusal::NotFound),
            Some(h) if h.game != j.game => Err(Refusal::WrongGame),
            Some(h) if h.version != j.version => Err(Refusal::Version { host: h.version.clone() }),
            // They would show their address to the host.
            Some(h) if h.relay_only && !j.obeys_relay_only => Err(Refusal::Version { host: NEWER.into() }),
            Some(h) => Ok((h.id, h.relay_only)),
            None => Err(Refusal::NotFound),
        };
        if found.is_err() {
            self.misses.take(ip);
            self.all_misses.take(EVERYONE);
            self.network_misses.take(network(ip));
        } else {
            self.joins.take(ip);
            self.network_joins.take(network(ip));
        }
        found.map(|(host, relay_only)| Found { host, relay: self.admit(j.guest), relay_only })
    }

    fn mac(&self, id: &EndpointId, until: u64) -> blake3::Hash {
        let mut hash = blake3::Hasher::new_keyed(&self.tokens);
        hash.update(id.as_bytes()).update(&until.to_be_bytes());
        hash.finalize()
    }

    /// The token says until when, and proves that it is from us and for this endpoint.
    pub fn admit(&self, id: EndpointId) -> Admission {
        let until = unix_time() + TOKEN_TIME;
        let token = format!("{until}.{}", self.mac(&id, until));
        Admission { token, udp_port: self.udp.0, udp_key: self.udp.1 }
    }

    /// May this endpoint, which has proven its key, use the relay?
    pub fn is_admitted(&self, id: &EndpointId, token: Option<&str>) -> bool {
        let parsed = token
            .and_then(|t| t.split_once('.'))
            .and_then(|(until, mac)| Some((until.parse::<u64>().ok()?, blake3::Hash::from_hex(mac).ok()?)));
        // Hashes compare in constant time.
        parsed.is_some_and(|(until, mac)| until >= unix_time() && self.mac(id, until) == mac)
    }
}

fn read(file: &Path) -> io::Result<HashMap<Code, (EndpointId, u64)>> {
    let text = match fs::read_to_string(file) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(HashMap::new()),
        text => text?,
    };
    let entry = |line: &str| {
        let mut words = line.split(' ');
        let mut next = || words.next();
        Some((next()?.parse().ok()?, (next()?.parse().ok()?, next()?.parse().ok()?)))
    };
    text.lines()
        .map(|l| entry(l).ok_or_else(|| io::Error::other(format!("{} is damaged", file.display()))))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ip(n: u8) -> IpAddr {
        [192, 0, 2, n].into()
    }
    fn directory(limits: Limits) -> Directory {
        Directory::new(&SecretKey::from_bytes(&[3; 32]), limits, 5459, None).unwrap()
    }
    fn join(code: Code, game: &str, version: &str) -> Join {
        let guest = SecretKey::from_bytes(&[9; 32]).public();
        Join { guest, code, game: game.into(), version: version.into(), obeys_relay_only: false }
    }

    #[test]
    fn codes_survive_a_restart() {
        let host = SecretKey::generate();
        let register = |d: &Directory, game: &str| {
            d.register(Register::new(&host, game, "1", false, 0, unix_time()), ip(1)).ok().unwrap().code
        };
        let first = directory(Limits::default());
        let code = register(&first, "a");
        assert_eq!(code, register(&first, "a"));
        assert_eq!(first.count(), 1);
        assert_ne!(code, register(&first, "b"));
        assert_eq!(code, register(&directory(Limits::default()), "a"));
        assert!(matches!(first.join(join(code, "b", "1"), ip(2)), Err(Refusal::WrongGame)));
        assert!(
            matches!(first.join(join(code, "a", "2"), ip(2)), Err(Refusal::Version { host }) if host == "1")
        );
        assert_eq!(first.join(join(code, "a", "1"), ip(2)).ok().unwrap().host, host.public());
        first.close(Close::new(&host, unix_time())).ok().unwrap();
        assert!(matches!(first.join(join(code, "a", "1"), ip(2)), Err(Refusal::NotFound)));
    }

    /// Nobody can have 40 bits collide on purpose, so the test puts the other host in the way itself.
    #[test]
    fn a_code_is_never_taken_over() {
        let file = std::env::temp_dir().join(format!("lilypad-codes-{}", std::process::id()));
        let open = || {
            let key = SecretKey::from_bytes(&[3; 32]);
            Directory::new(&key, Limits::default(), 5459, Some(file.clone())).unwrap()
        };
        let (first, second) = (SecretKey::generate(), SecretKey::generate());
        let register = |d: &Directory, key, keep| {
            d.register(Register::new(key, "a", "1", keep, 0, unix_time()), ip(1)).ok().unwrap().code
        };
        let find = |d: &Directory, code| d.join(join(code, "a", "1"), ip(2)).ok().map(|f| f.host);

        let d = open();
        let contested = d.code(&second.public(), "a", 0, 0);
        // Live: the holder stays, even if its code is not held for later.
        let host = |id| {
            let seen = Instant::now();
            Host { id, game: "a".into(), version: "1".into(), round: 0, relay_only: false, ip: ip(1), seen }
        };
        lock(&d.hosts).insert(contested, host(first.public()));
        let other = register(&d, &second, true);
        assert_ne!(other, contested);
        assert_eq!((find(&d, contested), find(&d, other)), (Some(first.public()), Some(second.public())));

        // Held while offline, also after a restart: players find nobody rather than somebody else.
        let d = open();
        d.keep(contested, first.public());
        d.save().unwrap();
        let d = open();
        assert_eq!(register(&d, &second, true), other);
        assert_eq!(find(&d, contested), None);

        // Only for those that ask for it.
        assert_eq!(lock(&d.kept).codes.len(), 2);
        register(&d, &SecretKey::generate(), false);
        assert_eq!(lock(&d.kept).codes.len(), 2);
        fs::write(&file, "junk").unwrap();
        assert!(Directory::new(&first, Limits::default(), 1, Some(file.clone())).is_err());
        fs::remove_file(&file).unwrap();
    }

    #[test]
    fn a_new_code_voids_the_old_one() {
        let new_hosts = Rate { burst: 3, every: Duration::from_secs(3600) };
        let d = directory(Limits { new_hosts, hosts_per_ip: 1, ..Default::default() });
        let host = SecretKey::generate();
        let ask = |d: &Directory, round| {
            d.register(Register::new(&host, "a", "1", false, round, unix_time()), ip(1)).map(|r| r.code)
        };
        let leads = |code| d.join(join(code, "a", "1"), ip(2)).is_ok();
        let codes = [0, 1, 2].map(|round| ask(&d, round).ok().unwrap());
        assert!(!leads(codes[0]) && !leads(codes[1]) && leads(codes[2]));
        assert_eq!(d.count(), 1);
        assert_eq!(ask(&d, 2).ok().unwrap(), codes[2], "still there");
        assert!(matches!(ask(&d, 1), Err(Refusal::Invalid)), "a late request does not bring it back");
        assert!(leads(codes[2]));
        let again = directory(Limits::default());
        assert_eq!(ask(&again, 2).ok().unwrap(), codes[2], "after a restart");

        // They cost as much as new hosts, or one key could try for the codes of others.
        assert!(matches!(ask(&d, 3), Err(Refusal::TooMany)));
        assert!(!leads(codes[2]), "void all the same");

        let both = Register::new(&host, "a", "1", true, 1, unix_time());
        assert!(matches!(again.register(both, ip(1)), Err(Refusal::Invalid)));
    }

    #[test]
    fn relay_only_hosts_are_for_guests_who_obey() {
        let host = SecretKey::generate();
        let register = |d: &Directory, relay_only| {
            let r = Register::new(&host, "a", "1", true, 0, unix_time()).relay_only(&host, relay_only);
            d.register(r, ip(1)).ok().unwrap().code
        };
        let ask = |d: &Directory, code, version, obeys_relay_only| {
            d.join(Join { obeys_relay_only, ..join(code, "a", version) }, ip(2)).map(|f| f.relay_only)
        };
        let d = directory(Limits::default());
        let code = register(&d, false);
        assert!(matches!((ask(&d, code, "1", false), ask(&d, code, "1", true)), (Ok(false), Ok(false))));
        for d in [d, directory(Limits::default())] {
            // Known already or not, it counts from the answer on.
            assert_eq!(register(&d, true), code);
            assert!(matches!(ask(&d, code, "1", true), Ok(true)));
            assert!(matches!(ask(&d, code, "1", false), Err(Refusal::Version { host }) if host == NEWER));
            assert!(matches!(ask(&d, code, "2", false), Err(Refusal::Version { host }) if host == "1"));
        }
    }

    #[test]
    fn requests_must_be_fresh_and_genuine() {
        let d = directory(Limits::default());
        let host = SecretKey::generate();
        let old = Register::new(&host, "a", "1", false, 0, unix_time() - 1000);
        assert!(matches!(d.register(old, ip(1)), Err(Refusal::Clock { .. })));
        let mut forged = Register::new(&host, "a", "1", false, 0, unix_time());
        forged.host = SecretKey::generate().public();
        assert!(matches!(d.register(forged, ip(1)), Err(Refusal::Invalid)));
        let odd = Register::new(&host, "a b\n", "1", false, 0, unix_time());
        assert!(matches!(d.register(odd, ip(1)), Err(Refusal::Invalid)));
        assert!(matches!(d.close(Close::new(&host, 0)), Err(Refusal::Clock { .. })));
    }

    #[test]
    fn limits_hold() {
        let new = |d: &Directory, from| {
            d.register(Register::new(&SecretKey::generate(), "a", "1", false, 0, unix_time()), ip(from)).err()
        };
        let d = directory(Limits { hosts: 5, hosts_per_ip: 3, ..Default::default() });
        assert_eq!((0..4).filter(|_| new(&d, 1).is_none()).count(), 3);
        assert!(new(&d, 2).is_none() && new(&d, 2).is_none());
        assert!(matches!(new(&d, 2), Some(Refusal::Full)) && d.is_full());

        // A network has room for four times as many as an address.
        let d = directory(Limits { hosts_per_ip: 3, ..Default::default() });
        assert_eq!((0..40).filter(|n| new(&d, n % 10).is_none()).count(), 12);
        let elsewhere = Register::new(&SecretKey::generate(), "a", "1", false, 0, unix_time());
        assert!(d.register(elsewhere, [198, 51, 100, 1].into()).is_ok());
    }

    /// Hosts whose address changes stay online, but do not get around the limits.
    #[test]
    fn moving_hosts_are_counted_where_there_is_room() {
        let d = directory(Limits { hosts_per_ip: 1, ..Default::default() });
        let register = |host: &SecretKey, from: IpAddr| {
            d.register(Register::new(host, "a", "1", false, 0, unix_time()), from).map(|r| r.code).ok()
        };
        let counted = |code| lock(&d.hosts)[&code].ip;
        let far = |n| IpAddr::from([198, 51, 100, n]);
        let (a, b) = (SecretKey::generate(), SecretKey::generate());
        let (code, _) = (register(&a, ip(1)).unwrap(), register(&b, ip(2)).unwrap());
        assert_eq!(register(&a, ip(2)), Some(code), "still online");
        assert_eq!(counted(code), ip(1), "no room for two at that address");
        assert_eq!(register(&a, ip(3)), Some(code));
        assert_eq!(counted(code), ip(3));

        for n in 0..4 {
            register(&SecretKey::generate(), far(n)).unwrap();
        }
        assert_eq!(register(&a, far(9)), Some(code));
        assert_eq!(counted(code), ip(3), "nor in that network");
        // Within a full network it may move.
        assert!(register(&SecretKey::generate(), ip(4)).is_some());
        assert!(register(&SecretKey::generate(), ip(5)).is_some());
        assert!(register(&SecretKey::generate(), ip(6)).is_none());
        assert_eq!(register(&a, ip(7)), Some(code));
        assert_eq!(counted(code), ip(7));
    }

    #[test]
    fn guessing_is_slow() {
        let d = directory(Limits::default());
        let host = SecretKey::generate();
        let code =
            d.register(Register::new(&host, "a", "1", false, 0, unix_time()), ip(1)).ok().unwrap().code;
        let guess = |n: u8, from| d.join(join(Code::from_hash(&[n; 32]), "a", "1"), ip(from)).err().unwrap();
        for n in 0..10 {
            assert!(matches!(guess(n, 7), Refusal::NotFound));
        }
        assert!(matches!(guess(11, 7), Refusal::TooMany));
        assert!(matches!(d.join(join(code, "a", "1"), ip(7)), Err(Refusal::TooMany)), "no oracle either");
        for _ in 0..30 {
            assert!(d.join(join(code, "a", "1"), ip(8)).is_ok(), "right codes do not count as guesses");
        }
    }

    #[test]
    fn right_codes_are_not_good_for_any_number_of_tokens() {
        let slow = |burst| Rate { burst, every: Duration::from_secs(3600) };
        let d = directory(Limits { joins: slow(3), network_joins: slow(5), ..Default::default() });
        let host = SecretKey::generate();
        let code =
            d.register(Register::new(&host, "a", "1", false, 0, unix_time()), ip(1)).ok().unwrap().code;
        let nobody = Code::from_hash(&[1; 32]);
        let ask = |code, version, from| d.join(join(code, "a", version), from).err();
        let far = [198, 51, 100, 1].into();

        // What does not succeed does not count.
        for _ in 0..4 {
            assert!(matches!(ask(nobody, "1", ip(2)), Some(Refusal::NotFound)));
            assert!(matches!(ask(code, "2", ip(2)), Some(Refusal::Version { .. })));
        }
        assert_eq!((0..9).filter(|_| ask(code, "1", ip(2)).is_none()).count(), 3);
        // From then on every code looks the same, and guessing is over as well.
        for code in [code, nobody] {
            assert!(matches!(ask(code, "1", ip(2)), Some(Refusal::TooMany)));
            assert!(matches!(ask(code, "2", ip(2)), Some(Refusal::TooMany)));
        }
        assert_eq!(
            (3..9).filter(|n| ask(code, "1", ip(*n)).is_none()).count(),
            2,
            "what the network has left"
        );
        assert!(matches!(ask(nobody, "1", ip(9)), Some(Refusal::TooMany)));
        assert!(ask(code, "1", far).is_none());
    }

    /// However many guess, others can still join.
    #[test]
    fn guessers_do_not_lock_out_the_rest() {
        let slow = |burst| Rate { burst, every: Duration::from_secs(3600) };
        let d = directory(Limits { all_misses: slow(20), ..Default::default() });
        let host = SecretKey::generate();
        let code =
            d.register(Register::new(&host, "a", "1", false, 0, unix_time()), ip(1)).ok().unwrap().code;
        let nobody = Code::from_hash(&[1; 32]);
        let mut guesses = 0;
        // A /48 has 65536 of these.
        for n in 0..100u16 {
            let from = std::net::Ipv6Addr::new(0x2001, 0xdb8, 7, n, 0, 0, 0, 1).into();
            guesses += (0..10)
                .filter(|_| matches!(d.join(join(nobody, "a", "1"), from), Err(Refusal::NotFound)))
                .count();
        }
        assert_eq!(guesses, 20, "then their network as a whole has to wait");
        assert!(d.join(join(code, "a", "1"), ip(8)).is_ok());
        assert!(d.join(join(code, "a", "1"), ip(8)).is_ok(), "right codes are no guesses");
        assert!(matches!(d.join(join(nobody, "a", "1"), ip(8)), Err(Refusal::NotFound)));
        assert!(matches!(d.join(join(code, "a", "1"), ip(9)), Err(Refusal::TooMany)), "one try per network");
    }

    /// The same with the real limits: somebody with a /48 tries 2250 codes from 225 addresses.
    #[test]
    fn one_network_cannot_use_up_the_real_limits() {
        let d = directory(Limits::default());
        let host = SecretKey::generate();
        let code =
            d.register(Register::new(&host, "a", "1", false, 0, unix_time()), ip(1)).ok().unwrap().code;
        let nobody = Code::from_hash(&[1; 32]);
        let inside = |n: u16| std::net::Ipv6Addr::new(0x2001, 0xdb8, 7, n, 0, 0, 0, 1).into();
        let elsewhere = |n: u16| std::net::Ipv6Addr::new(0x2001, 0xdb8, 8, n, 0, 0, 0, 1).into();
        let guess = |from| matches!(d.join(join(nobody, "a", "1"), from), Err(Refusal::NotFound));
        let heard = (0..2250).filter(|n| guess(inside(n / 10))).count();
        assert!((2000..=2250).contains(&heard), "{heard}");
        for n in 0..100 {
            assert!(d.join(join(code, "a", "1"), elsewhere(n)).is_ok());
        }
        assert!(d.join(join(code, "a", "1"), ip(2)).is_ok());
        // Neighbours in that network wait a minute at most; much less if the guessing is over.
        let start = Instant::now();
        while d.join(join(code, "a", "1"), inside(1000)).is_err() {
            assert!(start.elapsed() < Duration::from_secs(61));
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn tokens_are_personal_and_expire() {
        let d = directory(Limits::default());
        let (a, b) = (SecretKey::generate().public(), SecretKey::generate().public());
        let token = d.admit(a).token;
        assert!(d.is_admitted(&a, Some(&token)));
        assert!(directory(Limits::default()).is_admitted(&a, Some(&token)), "after a restart");
        assert!(!d.is_admitted(&b, Some(&token)));
        assert!(!d.is_admitted(&a, None) && !d.is_admitted(&a, Some("1.2")));
        let late = token.replacen(|c: char| c.is_ascii_digit(), "9", 1);
        assert!(!d.is_admitted(&a, Some(&late)));
        let past = unix_time() - 1;
        assert!(!d.is_admitted(&a, Some(&format!("{past}.{}", d.mac(&a, past)))));
    }
}
