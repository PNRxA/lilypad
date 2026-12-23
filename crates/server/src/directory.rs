//! Which code leads to which host.
//!
//! Codes are a keyed hash of the host's key, with a secret that only this server has: nobody can compute the
//! code of a key without asking, and asking is limited. After a restart hosts report back and get the same
//! codes. Those of permanent hosts are written down, so that they stay theirs while they are offline.

use crate::limits::{Meter, Rate, customer, lock};
use iroh::{EndpointId, SecretKey};
use lilypad::{Code, wire::*};
use std::{
    collections::{HashMap, hash_map::Entry},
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
    /// Hosts in total and per address.
    pub hosts: usize,
    pub hosts_per_ip: usize,
    /// New hosts per address.
    pub new_hosts: Rate,
    /// Requests of any kind per address, status included.
    pub requests: Rate,
    /// Codes that lead nowhere, per address and for everyone together.
    pub misses: Rate,
    pub all_misses: Rate,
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
    fn code(&self, id: &EndpointId, game: &str, nth: u8) -> Code {
        let mut hash = blake3::Hasher::new_keyed(&self.codes);
        hash.update(id.as_bytes()).update(&[nth]).update(game.as_bytes());
        Code::from_hash(hash.finalize().as_bytes())
    }

    pub fn register(&self, r: Register, ip: IpAddr) -> Result<Registered, Refusal> {
        if !valid_game(&r.game) || !valid_version(&r.version) || !r.is_genuine() {
            return Err(Refusal::Invalid);
        }
        Self::timely(r.time)?;
        let ip = customer(ip);
        let mut hosts = lock(&self.hosts);
        for nth in 0..4 {
            let code = self.code(&r.host, &r.game, nth);
            // Whoever has a code keeps it, online or not. The newcomer gets another one.
            if lock(&self.kept).codes.get(&code).is_some_and(|(id, _)| *id != r.host) {
                continue;
            }
            let total = hosts.len();
            let neighbours =
                if hosts.contains_key(&code) { 0 } else { hosts.values().filter(|h| h.ip == ip).count() };
            match hosts.entry(code) {
                Entry::Occupied(mut e) if e.get().id == r.host => {
                    let h = e.get_mut();
                    (h.version, h.ip, h.seen) = (r.version, ip, Instant::now());
                }
                Entry::Occupied(_) => continue,
                Entry::Vacant(e) => {
                    if neighbours >= self.limits.hosts_per_ip || !self.new_hosts.take(ip) {
                        return Err(Refusal::TooMany);
                    }
                    if total >= self.limits.hosts {
                        return Err(Refusal::Full);
                    }
                    tracing::info!(game = r.game, hosts = total + 1, "host {} is online", r.host.fmt_short());
                    let (id, game, version) = (r.host, r.game, r.version);
                    e.insert(Host { id, game, version, ip, seen: Instant::now() });
                }
            }
            if r.keep {
                self.keep(code, r.host);
            }
            return Ok(Registered { code, relay: self.admit(r.host) });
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

    /// Guesses are what is limited here, so a miss of any kind costs.
    pub fn join(&self, j: Join, ip: IpAddr) -> Result<Found, Refusal> {
        if !self.misses.allows(ip) || !self.all_misses.allows(EVERYONE) {
            return Err(Refusal::TooMany);
        }
        let found = match lock(&self.hosts).get(&j.code) {
            Some(h) if h.seen.elapsed() >= FORGET => Err(Refusal::NotFound),
            Some(h) if h.game != j.game => Err(Refusal::WrongGame),
            Some(h) if h.version != j.version => Err(Refusal::Version { host: h.version.clone() }),
            Some(h) => Ok(h.id),
            None => Err(Refusal::NotFound),
        };
        if found.is_err() {
            self.misses.take(ip);
            self.all_misses.take(EVERYONE);
        }
        found.map(|host| Found { host, relay: self.admit(j.guest) })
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
        Join { guest, code, game: game.into(), version: version.into() }
    }

    #[test]
    fn codes_survive_a_restart() {
        let host = SecretKey::generate();
        let register = |d: &Directory, game: &str| {
            d.register(Register::new(&host, game, "1", false, unix_time()), ip(1)).ok().unwrap().code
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
            d.register(Register::new(key, "a", "1", keep, unix_time()), ip(1)).ok().unwrap().code
        };
        let find = |d: &Directory, code| d.join(join(code, "a", "1"), ip(2)).ok().map(|f| f.host);

        let d = open();
        let contested = d.code(&second.public(), "a", 0);
        // Live: the holder stays, even if its code is not held for later.
        let host = |id| Host { id, game: "a".into(), version: "1".into(), ip: ip(1), seen: Instant::now() };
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
    fn requests_must_be_fresh_and_genuine() {
        let d = directory(Limits::default());
        let host = SecretKey::generate();
        let old = Register::new(&host, "a", "1", false, unix_time() - 1000);
        assert!(matches!(d.register(old, ip(1)), Err(Refusal::Clock { .. })));
        let mut forged = Register::new(&host, "a", "1", false, unix_time());
        forged.host = SecretKey::generate().public();
        assert!(matches!(d.register(forged, ip(1)), Err(Refusal::Invalid)));
        let odd = Register::new(&host, "a b\n", "1", false, unix_time());
        assert!(matches!(d.register(odd, ip(1)), Err(Refusal::Invalid)));
        assert!(matches!(d.close(Close::new(&host, 0)), Err(Refusal::Clock { .. })));
    }

    #[test]
    fn limits_hold() {
        let new = |d: &Directory, from| {
            d.register(Register::new(&SecretKey::generate(), "a", "1", false, unix_time()), ip(from)).err()
        };
        let d = directory(Limits { hosts: 5, hosts_per_ip: 3, ..Default::default() });
        assert_eq!((0..4).filter(|_| new(&d, 1).is_none()).count(), 3);
        assert!(new(&d, 2).is_none() && new(&d, 2).is_none());
        assert!(matches!(new(&d, 2), Some(Refusal::Full)) && d.is_full());
    }

    #[test]
    fn guessing_is_slow() {
        let d = directory(Limits::default());
        let host = SecretKey::generate();
        let code = d.register(Register::new(&host, "a", "1", false, unix_time()), ip(1)).ok().unwrap().code;
        let guess = |n: u8, from| d.join(join(Code::from_hash(&[n; 32]), "a", "1"), ip(from)).err().unwrap();
        for n in 0..10 {
            assert!(matches!(guess(n, 7), Refusal::NotFound));
        }
        assert!(matches!(guess(11, 7), Refusal::TooMany));
        assert!(matches!(d.join(join(code, "a", "1"), ip(7)), Err(Refusal::TooMany)), "no oracle either");
        for _ in 0..50 {
            assert!(d.join(join(code, "a", "1"), ip(8)).is_ok(), "right codes cost nothing");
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
