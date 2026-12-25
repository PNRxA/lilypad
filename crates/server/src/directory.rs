//! Which code leads to which host.
//!
//! Codes are a keyed hash of the host's key, with a secret that only this server has: nobody can compute the
//! code of a key without asking, and asking is limited. After a restart hosts report back and get the same
//! codes. Those of permanent hosts are written down, so that they stay theirs while they are offline, and also if
//! the server gets another key.

use crate::limits::{Meter, PER_NETWORK, Rate, customer, lock, network};
use iroh::{EndpointId, SecretKey};
use lilypad::{Code, wire::*};
use std::{
    collections::HashMap,
    fs,
    io::{self, Write},
    net::IpAddr,
    path::{Path, PathBuf},
    sync::Mutex,
    time::{Duration, Instant},
};

/// Difference between clocks, and age, that a signed request may have.
const CLOCK_SKEW: u64 = 120;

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
    /// Right codes per address and per network: each gives out a token for the relay, unless the version is wrong.
    pub joins: Rate,
    pub network_joins: Rate,
    /// How long an endpoint may (re)connect to the relay without asking again, in whole seconds. Hosts ask all the time.
    pub token_time: Duration,
}

impl Limits {
    /// So many hosts per address, and what else such an address needs: all of them come back at once after a restart of
    /// the server, and then report regularly. Fewer than usual change nothing else.
    pub fn allow_hosts_per_ip(&mut self, hosts: usize) {
        let usual = Limits::default();
        self.hosts_per_ip = hosts;
        let hosts = u32::try_from(hosts).unwrap_or(u32::MAX);
        let times = hosts.div_ceil(usual.hosts_per_ip as u32).clamp(1, 1000);
        self.new_hosts.burst = usual.new_hosts.burst.max(hosts);
        self.requests = Rate { burst: usual.requests.burst * times, every: usual.requests.every / times };
    }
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
            token_time: Duration::from_secs(48 * 3600),
        }
    }
}

/// Codes held for permanent hosts at a time. When there are more, those unused for the longest make room, but
/// not before this many days. Without a free place a host still gets its code, only not held.
const KEPT: usize = 10_000;
const KEPT_DAYS: u64 = 60;
/// Codes to try for a host before giving up.
const CHOICES: u8 = 4;

fn today() -> u64 {
    unix_time() / 86_400
}

/// Who a code is held for.
#[derive(PartialEq)]
struct Holder {
    id: EndpointId,
    /// The day it was last online.
    day: u64,
    /// Not known if an older server has written it down, until the host is back.
    game: Option<String>,
}

impl Holder {
    fn may_be(&self, id: &EndpointId, game: &str) -> bool {
        self.id == *id && self.game.as_deref().is_none_or(|g| g == game)
    }
}

struct Kept {
    codes: HashMap<Code, Holder>,
    changed: bool,
    /// It is full, and the log says so.
    warned: bool,
}

struct Host {
    id: EndpointId,
    game: String,
    version: String,
    round: u64,
    /// Told by the host with every registration, so it is known again when the host is.
    relay_only: bool,
    /// Likewise.
    needs_tag: bool,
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
    /// Only one at a time writes the file.
    saving: Mutex<()>,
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
            kept: Mutex::new(Kept { codes, changed: false, warned: false }),
            file,
            saving: Mutex::default(),
        })
    }

    /// Writes down which codes are held, if that has changed.
    pub fn save(&self) -> io::Result<()> {
        let Some(file) = &self.file else { return Ok(()) };
        let _saving = lock(&self.saving);
        let text: String = {
            let mut kept = lock(&self.kept);
            if !std::mem::take(&mut kept.changed) {
                return Ok(());
            }
            // Servers before 0.2.0 read the first three and ignore the rest of the line.
            let line = |(code, h): (&Code, &Holder)| match &h.game {
                Some(game) => format!("{code} {} {} {game}\n", h.id, h.day),
                None => format!("{code} {} {}\n", h.id, h.day),
            };
            kept.codes.iter().map(line).collect()
        };
        let new = file.with_extension("new");
        let written = write(&new, &text).and_then(|()| fs::rename(&new, file));
        if written.is_err() {
            lock(&self.kept).changed = true;
        }
        written
    }

    /// Holds this code for this host from now on.
    fn keep(&self, code: Code, id: EndpointId, game: &str) {
        let mut kept = lock(&self.kept);
        let today = today();
        if kept.codes.len() >= KEPT && !kept.codes.contains_key(&code) {
            let oldest = kept.codes.iter().map(|(c, h)| (h.day, *c)).min_by_key(|(day, _)| *day);
            match oldest {
                Some((day, c)) if day + KEPT_DAYS < today => drop(kept.codes.remove(&c)),
                _ => {
                    if !std::mem::replace(&mut kept.warned, true) {
                        tracing::warn!(
                            "{KEPT} codes are held: those of more hosts are not while they are offline"
                        );
                    }
                    return;
                }
            }
        }
        let holder = || Holder { id, day: today, game: Some(game.into()) };
        kept.changed |= kept.codes.insert(code, holder()) != Some(holder());
    }

    /// The code that is held for this host and game. It may be another one than the hash says: if that was taken
    /// at the time, or the server had another key.
    fn held(&self, id: &EndpointId, game: &str) -> Option<Code> {
        let kept = lock(&self.kept);
        let known = kept.codes.iter().find(|(_, h)| h.id == *id && h.game.as_deref() == Some(game));
        // If the game is not written down, the hash tells which one a code is for.
        let mut hashes = (0..CHOICES).map(|nth| self.code(id, game, 0, nth));
        known
            .map(|(code, _)| *code)
            .or_else(|| hashes.find(|c| kept.codes.get(c).is_some_and(|h| h.may_be(id, game))))
    }

    pub fn count_kept(&self) -> usize {
        lock(&self.kept).codes.len()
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
        // Where a host was counted that wants another code.
        let mut before = None;
        if let Some((code, h)) = known.and_then(|code| Some((code, hosts.get_mut(&code)?))) {
            if h.round == r.round {
                (h.version, h.seen) = (r.version, Instant::now());
                // Where there is no room for it, it still counts at its old address, or moving would be a way
                // around the limit. That is no reason to take a game offline.
                if moves {
                    h.ip = ip;
                }
                (h.relay_only, h.needs_tag) = (r.relay_only, r.needs_tag);
                if r.keep {
                    self.keep(code, r.host, &r.game);
                }
                return answer(code);
            }
            if h.round > r.round {
                // Has been on its way for a while.
                return Err(Refusal::Invalid);
            }
            // The old code is void, whatever becomes of the new one.
            before = hosts.remove(&code).map(|h| h.ip);
        }
        // As above: it goes on counting at its old address if there is no room at the new one.
        let counted = if self.has_room(&hosts, ip, None) { Some(ip) } else { before };
        let Some(counted) = counted.filter(|_| self.new_hosts.take(ip)) else {
            return Err(Refusal::TooMany);
        };
        if hosts.len() >= self.limits.hosts {
            return Err(Refusal::Full);
        }
        // Hosts that ask for another code do not want the one that is held.
        let held = if r.round == 0 { self.held(&r.host, &r.game) } else { None };
        let hashes = (0..CHOICES).map(|nth| self.code(&r.host, &r.game, r.round, nth));
        for code in held.into_iter().chain(hashes) {
            // Whoever has a code keeps it, online or not. The newcomer gets another one.
            let reserved = lock(&self.kept).codes.get(&code).is_some_and(|h| !h.may_be(&r.host, &r.game));
            if reserved || hosts.contains_key(&code) {
                continue;
            }
            tracing::info!(game = r.game, hosts = hosts.len() + 1, "host {} is online", r.host.fmt_short());
            let (id, game, version, round) = (r.host, r.game, r.version, r.round);
            let (relay_only, needs_tag, seen) = (r.relay_only, r.needs_tag, Instant::now());
            if r.keep {
                self.keep(code, id, &game);
            }
            let ip = counted;
            hosts.insert(code, Host { id, game, version, round, relay_only, needs_tag, ip, seen });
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
        let before = hosts.len();
        hosts.retain(|_, h| h.id != c.host);
        // Anybody can close what is not there, as often as they like.
        if hosts.len() < before {
            tracing::info!(hosts = hosts.len(), "host {} closed", c.host.fmt_short());
        }
        Ok(())
    }

    /// Guesses are what is limited here, so a code that leads nowhere, or to another game, costs. While many addresses
    /// guess, only those whose network has not are heard: right codes keep working for people who have nothing to do
    /// with it.
    ///
    /// Right codes have an allowance of their own, or one of them would be good for any number of tokens. That includes
    /// guests with the wrong version: they have not guessed, and would lock out everybody at their address. All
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
            // The host would not even say why it refuses them.
            Some(h) if h.needs_tag && !j.knows_tag => Err(Refusal::Version { host: NEWER.into() }),
            Some(h) => Ok((h.id, h.relay_only)),
            None => Err(Refusal::NotFound),
        };
        if matches!(found, Ok(_) | Err(Refusal::Version { .. })) {
            self.joins.take(ip);
            self.network_joins.take(network(ip));
        } else {
            self.misses.take(ip);
            self.all_misses.take(EVERYONE);
            self.network_misses.take(network(ip));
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
        let until = unix_time() + self.limits.token_time.as_secs();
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

/// For our eyes only, and on the disk when this returns: the file it replaces is gone afterwards.
fn write(file: &Path, text: &str) -> io::Result<()> {
    // One that was left behind keeps its permissions.
    let _ = fs::remove_file(file);
    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let mut file = options.open(file)?;
    file.write_all(text.as_bytes())?;
    file.sync_all()
}

/// Every line has code, key, day and game. The game is missing if the server was older.
fn read(file: &Path) -> io::Result<HashMap<Code, Holder>> {
    let text = match fs::read(file) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(HashMap::new()),
        text => text?,
    };
    let entry = |line: &str| {
        let mut words = line.splitn(4, ' ');
        let mut next = || words.next();
        let (code, id, day) = (next()?.parse().ok()?, next()?.parse().ok()?, next()?.parse().ok()?);
        let game = next().filter(|g| valid_game(g)).map(String::from);
        Some((code, Holder { id, day, game }))
    };
    let text = String::from_utf8_lossy(&text);
    let codes: HashMap<_, _> = text.lines().filter_map(entry).collect();
    // One host that loses its code is better than none that can play.
    let damaged = text.lines().filter(|l| entry(l).is_none()).count();
    if damaged > 0 {
        tracing::warn!(
            "{} is damaged: {damaged} of its lines make no sense and are left out",
            file.display()
        );
    }
    Ok(codes)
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
        Join {
            guest,
            code,
            game: game.into(),
            version: version.into(),
            obeys_relay_only: false,
            knows_tag: false,
        }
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
            Host {
                id,
                game: "a".into(),
                version: "1".into(),
                round: 0,
                relay_only: false,
                needs_tag: false,
                ip: ip(1),
                seen,
            }
        };
        lock(&d.hosts).insert(contested, host(first.public()));
        let other = register(&d, &second, true);
        assert_ne!(other, contested);
        assert_eq!((find(&d, contested), find(&d, other)), (Some(first.public()), Some(second.public())));

        // Held while offline, also after a restart: players find nobody rather than somebody else.
        let d = open();
        d.keep(contested, first.public(), "a");
        d.save().unwrap();
        let d = open();
        assert_eq!(register(&d, &second, true), other);
        assert_eq!(find(&d, contested), None);

        // Only for those that ask for it.
        assert_eq!(d.count_kept(), 2);
        register(&d, &SecretKey::generate(), false);
        assert_eq!(d.count_kept(), 2);
        fs::remove_file(&file).unwrap();
    }

    /// A directory that has read this, and the file.
    fn with_codes(name: &str, key: u8, text: impl AsRef<[u8]>) -> (Directory, PathBuf) {
        let file = std::env::temp_dir().join(format!("lilypad-{name}-{}", std::process::id()));
        fs::write(&file, text).unwrap();
        let key = SecretKey::from_bytes(&[key; 32]);
        (Directory::new(&key, Limits::default(), 5459, Some(file.clone())).unwrap(), file)
    }
    fn dedicated(d: &Directory, host: &SecretKey, game: &str) -> Code {
        d.register(Register::new(host, game, "1", true, 0, unix_time()), ip(1)).ok().unwrap().code
    }

    #[test]
    fn held_codes_survive_another_server_key() {
        let host = SecretKey::generate();
        let (d, file) = with_codes("rekeyed", 3, "");
        let codes = ["a", "b"].map(|game| dedicated(&d, &host, game));
        d.save().unwrap();
        #[cfg(unix)]
        {
            let mode = std::os::unix::fs::PermissionsExt::mode(&fs::metadata(&file).unwrap().permissions());
            assert_eq!(mode & 0o777, 0o600);
        }
        let text = fs::read(&file).unwrap();
        let (d, _) = with_codes("rekeyed", 4, &text);
        assert_ne!(codes[0], d.code(&host.public(), "a", 0, 0), "the hash says something else now");
        assert_eq!(["b", "a"].map(|game| dedicated(&d, &host, game)), [codes[1], codes[0]]);
        assert_eq!(d.count_kept(), 2);
        // Not what the hash would say, and still nobody else's.
        let (d, _) = with_codes("rekeyed", 4, &text);
        lock(&d.kept).codes.get_mut(&codes[0]).unwrap().id = SecretKey::generate().public();
        assert_ne!(dedicated(&d, &host, "a"), codes[0]);
        fs::remove_file(&file).unwrap();
    }

    /// The first choice was taken when the host came for the first time, and is free now.
    #[test]
    fn a_second_choice_stays() {
        let host = SecretKey::generate();
        let (d, _) = with_codes("second", 3, "");
        let second = d.code(&host.public(), "a", 0, 1);
        // Written by an older server, so without the game; that is learned when the host is back.
        let (d, file) = with_codes("second", 3, format!("{second} {} {}\n", host.public(), today() - 1));
        let other = dedicated(&d, &host, "b");
        assert_ne!(other, second, "held for another game of the same host");
        assert_eq!(dedicated(&d, &host, "a"), second);
        d.save().unwrap();
        let text = fs::read_to_string(&file).unwrap();
        let mut lines: Vec<_> = text.lines().map(String::from).collect();
        let mut expected = [(second, "a"), (other, "b")]
            .map(|(c, game)| format!("{c} {} {} {game}", host.public(), today()));
        lines.sort();
        expected.sort();
        assert_eq!(lines, expected);
        fs::remove_file(&file).unwrap();
    }

    #[test]
    fn damaged_lines_are_left_out() {
        let host = SecretKey::generate();
        let (d, _) = with_codes("damaged", 3, "");
        let code = d.code(&host.public(), "a", 0, 0);
        let mut text = format!("junk\n{code} {} {} a\n", host.public(), today()).into_bytes();
        text.extend(b"\xff\xfe\n7K3M-QX9D ");
        let (d, file) = with_codes("damaged", 3, text);
        assert_eq!(d.count_kept(), 1);
        assert_eq!(d.held(&host.public(), "a"), Some(code));
        fs::remove_file(&file).unwrap();
    }

    #[test]
    fn unused_codes_make_room() {
        let d = directory(Limits::default());
        let holder = |day| Holder { id: SecretKey::from_bytes(&[8; 32]).public(), day, game: None };
        let nth = |n: usize| Code::from_hash(blake3::hash(&n.to_be_bytes()).as_bytes());
        lock(&d.kept).codes.extend((0..KEPT).map(|n| (nth(n), holder(today()))));
        let host = SecretKey::generate();
        let code = dedicated(&d, &host, "a");
        assert!(!lock(&d.kept).codes.contains_key(&code) && lock(&d.kept).warned);
        lock(&d.kept).codes.insert(nth(7), holder(today() - KEPT_DAYS - 1));
        assert_eq!(dedicated(&d, &host, "a"), code);
        assert!(lock(&d.kept).codes.contains_key(&code) && !lock(&d.kept).codes.contains_key(&nth(7)));
        assert_eq!(d.count_kept(), KEPT);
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
    fn hosts_that_need_a_tag_are_for_guests_who_know() {
        let host = SecretKey::generate();
        let register = |d: &Directory, needs_tag| {
            let r = Register::new(&host, "a", "1", false, 0, unix_time());
            d.register(if needs_tag { r.needs_tag() } else { r }, ip(1)).ok().unwrap().code
        };
        let joins = Rate { burst: 5, every: Duration::from_secs(3600) };
        let d = directory(Limits { joins, ..Default::default() });
        let ask = |code, version, knows_tag| d.join(Join { knows_tag, ..join(code, "a", version) }, ip(2));
        let code = register(&d, false);
        assert!(ask(code, "1", false).is_ok() && ask(code, "1", true).is_ok());
        assert_eq!(register(&d, true), code);
        assert!(ask(code, "1", true).is_ok());
        assert!(matches!(ask(code, "1", false), Err(Refusal::Version { host }) if host == NEWER));
        assert!(matches!(ask(code, "2", false), Err(Refusal::Version { host }) if host == "1"));
        assert!(matches!(ask(code, "1", true), Err(Refusal::TooMany)), "both have cost as much as a join");
        // An older version of the game has taken its place.
        assert_eq!(register(&d, false), code);
        assert!(d.join(join(code, "a", "1"), ip(3)).is_ok());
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
        let ask = |host: &SecretKey, round, from: IpAddr| {
            d.register(Register::new(host, "a", "1", false, round, unix_time()), from).map(|r| r.code).ok()
        };
        let register = |host: &SecretKey, from| ask(host, 0, from);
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

        // The same when it asks for another code: at a full address, in a full network, and where there is room.
        let mut before = code;
        for (round, from, at) in [(1, ip(2), ip(7)), (2, far(9), ip(7)), (3, ip(8), ip(8))] {
            let new = ask(&a, round, from).expect("still online");
            assert!(new != before && !lock(&d.hosts).contains_key(&before));
            assert_eq!(counted(new), at);
            before = new;
        }
        // Only those who have been there before.
        assert!(ask(&SecretKey::generate(), 1, far(9)).is_none());
    }

    /// 100 hosts at one address come back after a restart of the server, and report from then on.
    #[test]
    fn the_other_limits_follow_the_hosts_per_address() {
        let mut limits = Limits::default();
        let same = |a: &Limits, b: &Limits| {
            let rates = |l: &Limits| [l.new_hosts, l.requests].map(|r| (r.burst, r.every));
            rates(a) == rates(b)
        };
        for few in [0, 5, 20] {
            limits.allow_hosts_per_ip(few);
            assert!(limits.hosts_per_ip == few && same(&limits, &Limits::default()));
        }
        limits.allow_hosts_per_ip(usize::MAX);
        assert!(directory(limits.clone()).may_ask(ip(1)), "nothing overflows");
        limits.allow_hosts_per_ip(100);
        let per_second = limits.requests.every.as_secs_f64().recip();
        assert!(per_second >= 4.0 * 100.0 / FORGET.as_secs_f64());
        let d = directory(limits);
        let new = || {
            let host = SecretKey::generate();
            d.may_ask(ip(1))
                && d.register(Register::new(&host, "a", "1", false, 0, unix_time()), ip(1)).is_ok()
        };
        assert_eq!((0..110).filter(|_| new()).count(), 100);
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

        // Wrong codes do not count.
        for _ in 0..8 {
            assert!(matches!(ask(nobody, "1", ip(2)), Some(Refusal::NotFound)));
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

    /// Somebody with an outdated game keeps trying. That is no guessing, and does not get in the way of others there.
    #[test]
    fn old_versions_are_no_guesses() {
        let slow = |burst| Rate { burst, every: Duration::from_secs(3600) };
        let limits = Limits { misses: slow(2), all_misses: slow(3), joins: slow(30), ..Default::default() };
        let host = SecretKey::generate();
        let online = |d: &Directory, relay_only, needs_tag| {
            let r = Register::new(&host, "a", "1", false, 0, unix_time()).relay_only(&host, relay_only);
            d.register(if needs_tag { r.needs_tag() } else { r }, ip(1)).ok().unwrap().code
        };
        let nobody = Code::from_hash(&[1; 32]);
        // Another version of the game, and a Lilypad that is too old for a host that hides everyone or needs a tag.
        for (version, relay_only, needs_tag) in [("2", false, false), ("1", true, false), ("1", false, true)]
        {
            let d = directory(limits.clone());
            let code = online(&d, relay_only, needs_tag);
            let old = || d.join(join(code, "a", version), ip(2)).err();
            let good = || Join { obeys_relay_only: true, knows_tag: true, ..join(code, "a", "1") };
            for _ in 0..20 {
                assert!(matches!(old(), Some(Refusal::Version { .. })));
            }
            assert!(d.join(good(), ip(2)).is_ok());
            // They do run out, and then every code gets the same answer.
            assert_eq!((0..20).filter(|_| matches!(old(), Some(Refusal::Version { .. }))).count(), 9);
            assert!(matches!(old(), Some(Refusal::TooMany)));
            assert!(matches!(d.join(good(), ip(2)), Err(Refusal::TooMany)));
            assert!(matches!(d.join(join(nobody, "a", "1"), ip(2)), Err(Refusal::TooMany)));
        }
        // Codes that lead nowhere, or to another game, cost as before.
        for (code, game) in [(None, "a"), (Some(()), "b")] {
            let d = directory(limits.clone());
            let right = online(&d, false, false);
            let miss = || d.join(join(code.map_or(nobody, |()| right), game, "1"), ip(2)).err();
            for _ in 0..2 {
                assert!(matches!(miss(), Some(Refusal::NotFound | Refusal::WrongGame)));
            }
            assert!(matches!(miss(), Some(Refusal::TooMany)));
        }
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
