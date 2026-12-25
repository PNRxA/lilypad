//! What games and server say to each other. Shared with `lilypad-server`; see docs/PROTOCOL.md.

use crate::Error;
use data_encoding::{BASE32_NOPAD, HEXLOWER};
use iroh::{EndpointId, SecretKey, Signature};
use serde::{Deserialize, Serialize};
use std::{fmt, str::FromStr, time::Duration};

/// "LILY" on a telephone.
pub const DEFAULT_PORT: u16 = 5459;
pub const REGISTER: &str = "/v1/register";
pub const CLOSE: &str = "/v1/close";
pub const JOIN: &str = "/v1/join";
/// Largest request or answer.
pub const MAX_BODY: usize = 4096;
/// How often a host says it is still there, and how long it is remembered without doing so.
pub const HEARTBEAT: Duration = Duration::from_secs(20);
pub const FORGET: Duration = Duration::from_secs(70);

/// What hosts before 0.2.0 speak. Whoever knew their key got their addresses, without any code.
pub const OLD_ALPN: &[u8] = b"lilypad/1";
/// The same if such a host is relay only.
pub const OLD_ALPN_RELAY_ONLY: &[u8] = b"lilypad/1 relay only";

pub fn old_alpn(relay_only: bool) -> &'static [u8] {
    if relay_only { OLD_ALPN_RELAY_ONLY } else { OLD_ALPN }
}

/// The game protocol between host and guest, since 0.2.0. Iroh tells the other side its addresses as soon as TLS is
/// done, so whoever may not have them has to fail before. This takes the right code, and knowing whether the host is
/// relay only: a guest who has not been told would give away their own.
pub fn alpn(host: &EndpointId, relay_only: bool, code: &Code) -> Vec<u8> {
    let mut hash = blake3::Hasher::new_derive_key("lilypad 2026 guest knows the code");
    hash.update(host.as_bytes()).update(&[relay_only.into()]).update(&code.0);
    protocol(&hash)
}

/// While there is no code. Not an empty list, with which TLS lets in those who do not name a protocol.
pub fn alpn_for_nobody() -> Vec<u8> {
    let mut hash = blake3::Hasher::new();
    hash.update(&SecretKey::generate().to_bytes());
    protocol(&hash)
}

/// About as long as a protocol's name may be. Somebody can offer as many as fit into 64 KiB, and each is a guess.
fn protocol(hash: &blake3::Hasher) -> Vec<u8> {
    let mut tag = [0; 122];
    hash.finalize_xof().fill(&mut tag);
    format!("lilypad/2 {}", HEXLOWER.encode(&tag)).into_bytes()
}

/// Most pins in an address.
const PINS: usize = 4;

/// A pin as text: the key in base32.
pub fn parse_pin(s: &str) -> Result<[u8; 32], Error> {
    let key = BASE32_NOPAD.decode(s.to_ascii_uppercase().as_bytes()).ok();
    key.and_then(|k| k.try_into().ok()).ok_or(Error::BadServerAddress)
}

pub fn show_pin(pin: &[u8; 32]) -> String {
    BASE32_NOPAD.encode(pin).to_ascii_lowercase()
}

/// Address of a lilypad server: `host[:port][/pin]`.
///
/// The pin is the server's public key. Without one the server must have a certificate that browsers accept. There can
/// be up to four with commas in between, and a server with any of these keys is trusted: `host/pin,pin`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ServerAddr {
    /// A name, an IPv4 address or an IPv6 address in brackets.
    pub host: String,
    pub port: u16,
    pub pins: Vec<[u8; 32]>,
}

impl FromStr for ServerAddr {
    type Err = Error;
    fn from_str(s: &str) -> Result<Self, Error> {
        let (place, text) = match s.trim().split_once('/') {
            Some((place, pins)) => (place, Some(pins)),
            None => (s.trim(), None),
        };
        let mut pins = Vec::new();
        for pin in text.into_iter().flat_map(|t| t.split(',')) {
            let pin = parse_pin(pin)?;
            if pins.len() == PINS || pins.contains(&pin) {
                return Err(Error::BadServerAddress);
            }
            pins.push(pin);
        }
        let (host, port) = match place.rsplit_once(':') {
            Some((host, port)) if !port.ends_with(']') => {
                (host, port.parse().ok().filter(|p| *p != 0).ok_or(Error::BadServerAddress)?)
            }
            _ => (place, DEFAULT_PORT),
        };
        let fits = match host.strip_prefix('[').and_then(|h| h.strip_suffix(']')) {
            Some(v6) => v6.parse::<std::net::Ipv6Addr>().is_ok(),
            None => {
                !host.is_empty()
                    && host.len() <= 253
                    && host.bytes().all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
            }
        };
        if !fits {
            return Err(Error::BadServerAddress);
        }
        Ok(ServerAddr { host: host.to_ascii_lowercase(), port, pins })
    }
}

impl fmt::Display for ServerAddr {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        write!(f, "{}:{}", self.host, self.port)?;
        let pins: Vec<_> = self.pins.iter().map(show_pin).collect();
        if pins.is_empty() { Ok(()) } else { write!(f, "/{}", pins.join(",")) }
    }
}

/// No I, L, O or U; what people type instead of the first three is understood.
const LETTERS: &[u8; 32] = b"0123456789ABCDEFGHJKMNPQRSTVWXYZ";
const CODE_LEN: usize = 8;

/// A join code such as `7K3M-QX9D`. Typing is forgiving: case, spaces and dashes do not matter.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(into = "String", try_from = "String")]
pub struct Code([u8; CODE_LEN]);

impl Code {
    /// 40 bits of a hash.
    pub fn from_hash(hash: &[u8; 32]) -> Code {
        let bits = hash[..5].iter().fold(0u64, |n, b| n << 8 | *b as u64);
        Code(std::array::from_fn(|i| LETTERS[(bits >> (5 * i) & 31) as usize]))
    }
}

impl FromStr for Code {
    type Err = Error;
    fn from_str(s: &str) -> Result<Self, Error> {
        let mut code = [0; CODE_LEN];
        let mut n = 0;
        for c in s
            .chars()
            .filter(|c| !c.is_whitespace() && !matches!(c, '-' | '\u{2010}'..='\u{2015}' | '_' | '.'))
        {
            let c = match c.to_ascii_uppercase() {
                'O' => '0',
                'I' | 'L' => '1',
                'U' => 'V',
                c => c,
            };
            *code.get_mut(n).ok_or(Error::BadCode)? =
                u8::try_from(c).ok().filter(|c| LETTERS.contains(c)).ok_or(Error::BadCode)?;
            n += 1;
        }
        if n == CODE_LEN { Ok(Code(code)) } else { Err(Error::BadCode) }
    }
}

impl TryFrom<String> for Code {
    type Error = Error;
    fn try_from(s: String) -> Result<Self, Error> {
        s.parse()
    }
}

impl From<Code> for String {
    fn from(c: Code) -> String {
        c.to_string()
    }
}

impl fmt::Display for Code {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        let (a, b) = self.0.split_at(CODE_LEN / 2);
        write!(f, "{}-{}", String::from_utf8_lossy(a), String::from_utf8_lossy(b))
    }
}

/// Codes are secrets of a sort, and structs get logged.
impl fmt::Debug for Code {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str("Code(..)")
    }
}

/// Names that games may have: short, lower case, nothing that needs escaping.
pub fn valid_game(s: &str) -> bool {
    (1..=48).contains(&s.len())
        && s.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b"-_.".contains(&b))
}

/// A version from somebody who may not keep to that.
pub fn shorten(version: &str) -> String {
    version.chars().filter(|c| !c.is_control()).take(48).collect()
}

pub fn valid_version(s: &str) -> bool {
    (1..=48).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_graphic())
}

/// Puts a game online, or says that it still is. Signed with the host's key.
#[derive(Serialize, Deserialize)]
pub struct Register {
    pub host: EndpointId,
    pub game: String,
    pub version: String,
    /// The host has a permanent key: hold its code for it while it is offline.
    pub keep: bool,
    /// Counts up when the host wants another code; the one before is void then. Since 0.1.1, and not possible
    /// together with `keep`.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub round: u64,
    /// Nobody in this session may see anybody's address: guests have to be relay only as well. Since 0.1.5. Older
    /// servers take the signature for a wrong one and refuse, so the host cannot go online there by mistake.
    #[serde(default, skip_serializing_if = "is_false")]
    pub relay_only: bool,
    /// The host lets in only those who know about [`alpn`]. Since 0.2.0. Not signed, as older servers would take the
    /// signature for a wrong one, and this host can do without them. Whoever changes it only changes what older guests
    /// are told: they do not get in either way.
    #[serde(default, skip_serializing_if = "is_false")]
    pub needs_tag: bool,
    /// The server's clock, in seconds. Hosts learn it from [`Refusal::Clock`].
    pub time: u64,
    pub sig: String,
}

fn is_false(b: &bool) -> bool {
    !*b
}

fn is_zero(n: &u64) -> bool {
    *n == 0
}

/// Takes it offline.
#[derive(Serialize, Deserialize)]
pub struct Close {
    pub host: EndpointId,
    pub time: u64,
    pub sig: String,
}

#[derive(Serialize, Deserialize)]
pub struct Join {
    pub guest: EndpointId,
    pub game: String,
    pub version: String,
    pub code: Code,
    /// This guest obeys [`Found::relay_only`]. Those before 0.1.5 do not say so, and do not get to such hosts.
    #[serde(default)]
    pub obeys_relay_only: bool,
    /// This guest knows about [`alpn`]. Those before 0.2.0 do not say so, and are told to update instead of failing
    /// at hosts with [`Register::needs_tag`].
    #[serde(default)]
    pub knows_tag: bool,
}

#[derive(Serialize, Deserialize)]
pub struct Registered {
    pub code: Code,
    pub relay: Admission,
    /// This server knows about [`Register::round`]. Those before 0.1.1 do not say so.
    #[serde(default)]
    pub renews: bool,
}

#[derive(Serialize, Deserialize)]
pub struct Found {
    pub host: EndpointId,
    pub relay: Admission,
    /// See [`Register::relay_only`].
    #[serde(default, skip_serializing_if = "is_false")]
    pub relay_only: bool,
}

/// Why the relay turns somebody away whose token is no good, in all versions of the server.
pub const NOT_ADMITTED: &str = "not admitted";

/// What it takes to use the relay.
#[derive(Clone, Serialize, Deserialize)]
pub struct Admission {
    /// Good for one endpoint key and a limited time.
    pub token: String,
    /// Where the server answers address discovery over QUIC.
    pub udp_port: u16,
    /// The key it uses there.
    pub udp_key: EndpointId,
}

/// What guests from before 0.1.5 get as the version of a host that is relay only, and those from before 0.2.0 as that
/// of any newer host. They show it to the player as
/// "Your friend's game has a different version (...). Both of you need the same one."
pub const NEWER: &str = "newer, please update yours";

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "error", rename_all = "snake_case")]
pub enum Refusal {
    /// The request is too old or from the future. This is the time here.
    Clock {
        now: u64,
    },
    NotFound,
    WrongGame,
    Version {
        host: String,
    },
    TooMany,
    Full,
    Invalid,
}

impl Register {
    pub fn new(key: &SecretKey, game: &str, version: &str, keep: bool, round: u64, time: u64) -> Self {
        let (host, game, version) = (key.public(), game.to_string(), version.to_string());
        let (relay_only, needs_tag, sig) = (false, false, String::new());
        Register { host, game, version, keep, round, relay_only, needs_tag, time, sig }.signed(key)
    }
    pub fn relay_only(mut self, key: &SecretKey, relay_only: bool) -> Self {
        self.relay_only = relay_only;
        self.signed(key)
    }
    pub fn needs_tag(mut self) -> Self {
        self.needs_tag = true;
        self
    }
    fn signed(mut self, key: &SecretKey) -> Self {
        self.sig = sign(key, &self.message());
        self
    }
    pub fn is_genuine(&self) -> bool {
        verify(&self.host, &self.message(), &self.sig)
    }
    /// Without a round and `relay_only` it is the same as in 0.1.0.
    fn message(&self) -> String {
        let Register { host, game, version, keep, round, relay_only, time, .. } = self;
        let round = if *round == 0 { String::new() } else { format!("\n{round}") };
        let relay_only = if *relay_only { "\nrelay only" } else { "" };
        format!("lilypad/1 register\n{host}\n{game}\n{version}\n{keep}\n{time}{round}{relay_only}")
    }
}

impl Close {
    pub fn new(key: &SecretKey, time: u64) -> Self {
        let host = key.public();
        Close { host, time, sig: sign(key, &Self::message(&host, time)) }
    }
    pub fn is_genuine(&self) -> bool {
        verify(&self.host, &Self::message(&self.host, self.time), &self.sig)
    }
    fn message(host: &EndpointId, time: u64) -> String {
        format!("lilypad/1 close\n{host}\n{time}")
    }
}

fn sign(key: &SecretKey, message: &str) -> String {
    HEXLOWER.encode(&key.sign(message.as_bytes()).to_bytes())
}

fn verify(key: &EndpointId, message: &str, sig: &str) -> bool {
    let sig = HEXLOWER.decode(sig.as_bytes()).ok().and_then(|s| s.try_into().ok());
    sig.is_some_and(|s| key.verify(message.as_bytes(), &Signature::from_bytes(&s)).is_ok())
}

pub fn unix_time() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codes_forgive_typing() {
        let code = Code::from_hash(&[0xa7; 32]);
        let shown = code.to_string();
        assert_eq!(shown.len(), 9);
        for typed in [
            shown.clone(),
            shown.to_lowercase(),
            shown.replace('-', " "),
            format!("  {}\n", shown.replace('-', "")),
        ] {
            assert_eq!(typed.parse::<Code>().unwrap(), code, "{typed}");
        }
        assert_eq!("oil1-uuuu".parse::<Code>().unwrap().to_string(), "0111-VVVV");
        for bad in ["", "ABC", "ABCD-EFG!", "ABCD-EFGHJ", "ABCD-EFGé"] {
            assert!(bad.parse::<Code>().is_err(), "{bad}");
        }
        assert!(!format!("{code:?}").contains(&shown));
    }

    #[test]
    fn addresses() {
        let pin = [7; 32];
        let full = ServerAddr { host: "lily.example.net".into(), port: 1234, pins: vec![pin] };
        assert_eq!(full.to_string().parse::<ServerAddr>().unwrap(), full);
        assert_eq!(full.to_string().split_once('/').unwrap().1.len(), 52);
        let short: ServerAddr = " Lily.example.net ".parse().unwrap();
        assert_eq!((short.host.as_str(), short.port), ("lily.example.net", DEFAULT_PORT));
        assert!(short.pins.is_empty());
        let v6: ServerAddr = "[2001:db8::1]".parse().unwrap();
        assert_eq!((v6.host.as_str(), v6.port), ("[2001:db8::1]", DEFAULT_PORT));
        assert_eq!("[::1]:9".parse::<ServerAddr>().unwrap().port, 9);
        for bad in ["", "a:b", "a:0", "a/short", "2001:db8::1", "[x]", "a b", "http://a", "a:1/"] {
            assert!(bad.parse::<ServerAddr>().is_err(), "{bad}");
        }

        let pins = |keys: &[u8]| keys.iter().map(|k| show_pin(&[*k; 32])).collect::<Vec<_>>().join(",");
        for keys in [&[1][..], &[2, 1], &[1, 2, 3, 4]] {
            let text = format!("a:1/{}", pins(keys));
            let addr: ServerAddr = text.parse().unwrap();
            assert_eq!(addr.pins, keys.iter().map(|k| [*k; 32]).collect::<Vec<_>>());
            assert_eq!(addr.to_string(), text);
            assert_eq!(text.to_uppercase().parse::<ServerAddr>().unwrap(), addr);
        }
        let one = pins(&[1]);
        for bad in [
            pins(&[1, 2, 3, 4, 5]),
            pins(&[1, 2, 1]),
            format!("{one},{}", one.to_uppercase()),
            format!("{one},"),
            format!(",{one}"),
            format!("{one},short"),
            format!("{one}/{}", pins(&[2])),
        ] {
            assert!(format!("a/{bad}").parse::<ServerAddr>().is_err(), "{bad}");
        }
    }

    /// Requests and answers without the new parts look the way 0.1.0 wrote them, and the other way round.
    #[test]
    fn the_first_version_is_understood() {
        let key = SecretKey::from_bytes(&[1; 32]);
        let r = Register::new(&key, "a", "1", true, 0, 5);
        let old = format!("lilypad/1 register\n{}\na\n1\ntrue\n5", key.public());
        assert_eq!(r.sig, sign(&key, &old));
        let text = serde_json::to_string(&r).unwrap();
        assert!(!text.contains("round") && !text.contains("relay_only") && !text.contains("needs_tag"));
        assert!(serde_json::from_str::<Register>(&text).unwrap().is_genuine());
        let relay = Admission { token: "t".into(), udp_port: 1, udp_key: key.public() };
        let relay = serde_json::to_value(relay).unwrap();
        let answer = serde_json::json!({"code": "0000-0000", "relay": relay});
        assert!(!serde_json::from_value::<Registered>(answer).unwrap().renews);
        let answer = serde_json::json!({"host": key.public(), "relay": relay});
        let found: Found = serde_json::from_value(answer.clone()).unwrap();
        assert!(!found.relay_only);
        assert_eq!(serde_json::to_value(found).unwrap(), answer);
        let ask =
            serde_json::json!({"guest": key.public(), "game": "a", "version": "1", "code": "0000-0000"});
        let ask: Join = serde_json::from_value(ask).unwrap();
        assert!(!ask.obeys_relay_only && !ask.knows_tag);

        // Servers before 0.1.5 do not see the new part, and must not accept the rest.
        let r = Register::new(&key, "a", "1", true, 0, 5).relay_only(&key, true);
        assert!(r.is_genuine());
        assert!(!verify(&key.public(), &old, &r.sig));
        assert_eq!(shorten(NEWER), NEWER);

        // Servers before 0.2.0 do not see this one either, and do accept the rest.
        let r = Register::new(&key, "a", "1", true, 0, 5).needs_tag();
        assert!(r.is_genuine() && verify(&key.public(), &old, &r.sig));
        assert!(serde_json::from_str::<Register>(&serde_json::to_string(&r).unwrap()).unwrap().needs_tag);
    }

    #[test]
    fn tags_name_the_host_and_the_code() {
        let host = |n| SecretKey::from_bytes(&[n; 32]).public();
        let code = |n| Code::from_hash(&[n; 32]);
        let tags = [
            alpn(&host(1), false, &code(1)),
            alpn(&host(1), true, &code(1)),
            alpn(&host(1), false, &code(2)),
            alpn(&host(2), false, &code(1)),
            alpn_for_nobody(),
            alpn_for_nobody(),
        ];
        assert_eq!(tags.iter().collect::<std::collections::HashSet<_>>().len(), tags.len());
        assert!(tags.iter().all(|t| t.len() == 254 && t.starts_with(b"lilypad/2 ")));
        // Other versions have to come to the same.
        assert_eq!(tags[0], alpn(&host(1), false, &code(1).to_string().to_lowercase().parse().unwrap()));
        assert_eq!(
            String::from_utf8_lossy(&tags[0][..74]),
            "lilypad/2 9c557b4ec957d5ad4d4ebd96cf24086e091d865f292779fa0eb3a8474f575f22"
        );
    }

    #[test]
    fn versions_are_shortened() {
        assert_eq!(shorten(&"é\n".repeat(100)), "é".repeat(48));
    }

    #[test]
    fn registrations_are_signed() {
        let key = SecretKey::generate();
        let mut r = Register::new(&key, "tumblefire", "14", false, 0, 5);
        assert!(r.is_genuine());
        r.keep = true;
        assert!(!r.is_genuine());
        r = Register::new(&key, "tumblefire", "14", false, 0, 5);
        r.version = "15".into();
        assert!(!r.is_genuine());
        r = Register::new(&key, "tumblefire", "14", false, 3, 5);
        assert!(r.is_genuine());
        r.round = 0;
        assert!(!r.is_genuine());
        r = Register::new(&key, "tumblefire", "14", false, 3, 5).relay_only(&key, true);
        assert!(r.is_genuine());
        r.relay_only = false;
        assert!(!r.is_genuine());
        let mut c = Close::new(&key, 5);
        assert!(c.is_genuine());
        c.host = SecretKey::generate().public();
        assert!(!c.is_genuine());
    }
}
