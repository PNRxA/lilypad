//! Talking to the lilypad server: trust, requests, and an iroh endpoint that uses nothing else.

use crate::{Error, wire::*};
use iroh::{
    Endpoint, RelayConfig, RelayMap, RelayMode, RelayUrl, SecretKey,
    dns::{BoxIter, DnsError, DnsResolver, Resolver, TxtRecordData},
    endpoint::{NetReportConfig, PortmapperConfig, QuicTransportConfig, RelayStatus, VarInt, presets},
};
use iroh_relay::{RelayQuicConfig, tls::CaTlsConfig};
use rustls::{
    CertificateError, DigitallySignedStruct, SignatureScheme,
    client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier},
    crypto::{CryptoProvider, WebPkiSupportedAlgorithms},
    pki_types::{CertificateDer, ServerName, UnixTime},
    server::ParsedCertificate,
};
use serde::{Serialize, de::DeserializeOwned};
use std::{
    future::Future,
    io,
    net::{IpAddr, Ipv4Addr, Ipv6Addr},
    pin::Pin,
    sync::{
        Arc, PoisonError, RwLock,
        atomic::{AtomicBool, AtomicU64, Ordering::Relaxed},
    },
    time::Duration,
};

/// Connections that one guest may have open at once.
const STREAMS: u32 = 16;

/// Trusts a server by its key, or by a certificate from a known authority if no key is configured.
#[derive(Debug)]
struct Trust {
    keys: Vec<[u8; 32]>,
    also: Option<UdpKey>,
    web: Option<Arc<dyn ServerCertVerifier>>,
    algorithms: WebPkiSupportedAlgorithms,
}

/// The key the server uses for address discovery, as the directory has told last: it can change while we are online.
#[derive(Clone, Debug)]
struct UdpKey(Arc<RwLock<[u8; 32]>>);

impl UdpKey {
    fn new(admission: &Admission) -> UdpKey {
        UdpKey(Arc::new(RwLock::new(*admission.udp_key.as_bytes())))
    }
    fn is(&self, key: &[u8; 32]) -> bool {
        *self.0.read().unwrap_or_else(PoisonError::into_inner) == *key
    }
    fn learn(&self, admission: &Admission) {
        *self.0.write().unwrap_or_else(PoisonError::into_inner) = *admission.udp_key.as_bytes();
    }
}

/// The key in an Ed25519 certificate.
fn key_of(cert: &CertificateDer) -> Option<[u8; 32]> {
    const ED25519: [u8; 12] = [0x30, 0x2a, 0x30, 0x05, 0x06, 0x03, 0x2b, 0x65, 0x70, 0x03, 0x21, 0x00];
    let parsed = ParsedCertificate::try_from(cert).ok()?;
    parsed.subject_public_key_info().strip_prefix(&ED25519)?.try_into().ok()
}

impl ServerCertVerifier for Trust {
    fn verify_server_cert(
        &self,
        cert: &CertificateDer,
        intermediates: &[CertificateDer],
        name: &ServerName,
        ocsp: &[u8],
        now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        // Names and dates in the certificate mean nothing here; that the server has the key is checked below.
        let trusted = |k: &[u8; 32]| self.keys.contains(k) || self.also.as_ref().is_some_and(|a| a.is(k));
        if key_of(cert).is_some_and(|k| trusted(&k)) {
            return Ok(ServerCertVerified::assertion());
        }
        match &self.web {
            Some(web) => web.verify_server_cert(cert, intermediates, name, ocsp, now),
            None => Err(CertificateError::UnknownIssuer.into()),
        }
    }
    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer,
        sig: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(message, cert, sig, &self.algorithms)
    }
    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer,
        sig: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(message, cert, sig, &self.algorithms)
    }
    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.algorithms.supported_schemes()
    }
}

/// Our own, passed along explicitly: the process-wide default is the game's business.
fn provider() -> Arc<CryptoProvider> {
    iroh_relay::tls::default_provider()
}

fn trust(addr: &ServerAddr, also: Option<UdpKey>) -> CaTlsConfig {
    let keys = addr.pins.clone();
    let web = addr.pins.is_empty();
    CaTlsConfig::custom_server_cert_verifier(Arc::new(move |provider: Arc<CryptoProvider>| {
        let algorithms = provider.signature_verification_algorithms;
        let web = web.then(|| CaTlsConfig::embedded().server_cert_verifier(provider)).transpose()?;
        Ok(Arc::new(Trust { keys: keys.clone(), also: also.clone(), web, algorithms }))
    }))
}

/// Asks the operating system, like every other program. Iroh's own resolver would fall back to public ones.
#[derive(Debug, Clone)]
struct SystemDns;

type Answer<T> = Pin<Box<dyn Future<Output = Result<BoxIter<T>, DnsError>> + Send>>;

async fn lookup(host: String) -> Vec<IpAddr> {
    let host = host.trim_end_matches('.').to_string();
    match tokio::net::lookup_host((host, 0)).await {
        Ok(found) => found.map(|a| a.ip()).collect(),
        Err(e) => {
            tracing::debug!("name lookup: {e}");
            Vec::new()
        }
    }
}

impl Resolver for SystemDns {
    fn lookup_ipv4(&self, host: String) -> Answer<Ipv4Addr> {
        Box::pin(async {
            let v4 = |ip| if let IpAddr::V4(ip) = ip { Some(ip) } else { None };
            Ok(Box::new(lookup(host).await.into_iter().filter_map(v4)) as _)
        })
    }
    fn lookup_ipv6(&self, host: String) -> Answer<Ipv6Addr> {
        Box::pin(async {
            let v6 = |ip| if let IpAddr::V6(ip) = ip { Some(ip) } else { None };
            Ok(Box::new(lookup(host).await.into_iter().filter_map(v6)) as _)
        })
    }
    fn lookup_txt(&self, _: String) -> Answer<TxtRecordData> {
        Box::pin(async { Ok(Box::new(std::iter::empty()) as _) })
    }
    fn clear_cache(&self) {}
    fn reset(&self) -> Box<dyn Resolver> {
        Box::new(SystemDns)
    }
}

/// An endpoint's way to the relay, for longer than its first token is good.
pub struct RelayLink {
    endpoint: Endpoint,
    url: RelayUrl,
    /// Counts the URLs there have been.
    nth: u64,
    udp_key: UdpKey,
}

impl RelayLink {
    /// Has the relay refused the token? Not if this is still about one that has been replaced.
    pub fn is_refused(&self, relays: &[RelayStatus]) -> bool {
        relays.iter().any(|r| *r.url() == self.url && r.auth_denied_reason() == Some(NOT_ADMITTED))
    }

    /// With every answer of the directory.
    pub fn learn(&self, admission: &Admission) {
        self.udp_key.learn(admission);
    }

    /// For the next connection that iroh begins. The one there is goes on with its old token, also when it has to dial
    /// again: see `replace`.
    pub async fn renew(&self, directory: &Directory, admission: &Admission) {
        self.endpoint.insert_relay(self.url.clone(), directory.relay_at(&self.url, admission)).await;
    }

    /// Begins anew with this token. Iroh reads the token only when it starts to use a relay, and never stops trying with
    /// the one it had. So the relay gets a URL that iroh takes for another relay's. Only the fragment differs, which is
    /// never sent and not part of what is signed: the server, proxies and the other side notice nothing. The old
    /// connection ends after a minute without use.
    pub async fn replace(&mut self, directory: &Directory, admission: &Admission) -> Result<(), Error> {
        self.nth += 1;
        let new = directory.relay_url(self.nth)?;
        self.endpoint.insert_relay(new.clone(), directory.relay_at(&new, admission)).await;
        self.endpoint.remove_relay(&self.url).await;
        self.url = new;
        Ok(())
    }
}

/// The directory half of the server.
pub struct Directory {
    http: reqwest::Client,
    addr: ServerAddr,
    /// The server's clock minus ours, in wrapping seconds.
    ahead: AtomicU64,
    pub map_ports: AtomicBool,
}

impl Directory {
    pub fn new(addr: ServerAddr) -> Result<Directory, Error> {
        let local = |e: &dyn std::fmt::Display| Error::Local(e.to_string());
        let tls = trust(&addr, None).client_config(provider()).map_err(|e| local(&e))?;
        let http = reqwest::Client::builder()
            .tls_backend_preconfigured(tls)
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(Duration::from_secs(5))
            .timeout(Duration::from_secs(8))
            .tcp_nodelay(true)
            .build()
            .map_err(|e| local(&e))?;
        Ok(Directory { http, addr, ahead: AtomicU64::new(0), map_ports: AtomicBool::new(true) })
    }

    async fn ask<T: DeserializeOwned>(&self, path: &str, body: &impl Serialize) -> Result<T, Failure> {
        let body = serde_json::to_vec(body).map_err(|_| Error::ServerUnreachable)?;
        let url = format!("https://{}:{}{path}", self.addr.host, self.addr.port);
        let request = self.http.post(url).header("content-type", "application/json").body(body);
        let mut answer = request.send().await.map_err(unreachable)?;
        let status = answer.status();
        let mut text = Vec::new();
        while let Some(part) = answer.chunk().await.map_err(unreachable)? {
            text.extend_from_slice(&part);
            if text.len() > MAX_BODY {
                return Err(Error::ServerUnreachable.into());
            }
        }
        if status.is_success() {
            return serde_json::from_slice(&text).map_err(|_| Error::ServerUnreachable.into());
        }
        Err(match serde_json::from_slice(&text) {
            Ok(Refusal::Clock { now }) => Failure::Clock(now),
            Ok(Refusal::NotFound) => Error::CodeNotFound.into(),
            Ok(Refusal::WrongGame) => Error::WrongGame.into(),
            Ok(Refusal::Version { host }) => Error::VersionMismatch { host: shorten(&host) }.into(),
            Ok(Refusal::TooMany) => Error::TooManyAttempts.into(),
            Ok(Refusal::Full) => Error::ServerFull.into(),
            Ok(Refusal::Invalid) => Error::Local("the server refused the request".into()).into(),
            Err(_) => Error::ServerUnreachable.into(),
        })
    }

    /// Signed requests carry the server's time. If our clock is off, the first answer says by how much.
    async fn ask_signed<T: DeserializeOwned, B: Serialize>(
        &self,
        path: &str,
        body: impl Fn(u64) -> B,
    ) -> Result<T, Error> {
        let time = || unix_time().wrapping_add(self.ahead.load(Relaxed));
        match self.ask(path, &body(time())).await {
            Err(Failure::Clock(now)) => {
                self.ahead.store(now.wrapping_sub(unix_time()), Relaxed);
                self.ask(path, &body(time())).await.map_err(Failure::into)
            }
            other => other.map_err(Failure::into),
        }
    }

    pub async fn register(
        &self,
        key: &SecretKey,
        game: &str,
        version: &str,
        keep: bool,
        round: u64,
        relay_only: bool,
    ) -> Result<Registered, Error> {
        let request = |time| {
            Register::new(key, game, version, keep, round, time).relay_only(key, relay_only).needs_tag()
        };
        self.ask_signed(REGISTER, request).await
    }

    pub async fn close(&self, key: &SecretKey) -> Result<(), Error> {
        self.ask_signed(CLOSE, |time| Close::new(key, time)).await
    }

    pub async fn join(&self, request: &Join) -> Result<Found, Error> {
        self.ask(JOIN, request).await.map_err(Failure::into)
    }

    /// Where the relay is, as seen from here. The nth URL leads to the same place as the others.
    pub fn relay_url(&self, nth: u64) -> Result<RelayUrl, Error> {
        let fragment = if nth == 0 { String::new() } else { format!("#{nth}") };
        let url = format!("https://{}:{}/{fragment}", self.addr.host, self.addr.port);
        url.parse().map_err(|_| Error::BadServerAddress)
    }

    /// With the way in.
    fn relay_at(&self, url: &RelayUrl, admission: &Admission) -> Arc<RelayConfig> {
        let quic = RelayQuicConfig::new(admission.udp_port);
        Arc::new(RelayConfig::new(url.clone(), Some(quic)).with_auth_token(&admission.token))
    }

    /// An endpoint that knows no server but ours. Nobody can connect to it yet.
    pub async fn endpoint(
        &self,
        key: SecretKey,
        admission: &Admission,
        relay_only: bool,
    ) -> Result<(Endpoint, RelayLink), Error> {
        // Bounds what a slow game makes us buffer, per guest: 2 MiB each way.
        let quic = QuicTransportConfig::builder()
            .max_concurrent_bidi_streams(VarInt::from_u32(STREAMS))
            .max_concurrent_uni_streams(VarInt::from_u32(0))
            .stream_receive_window(VarInt::from_u32(1 << 20))
            .receive_window(VarInt::from_u32(2 << 20))
            .send_window(2 << 20)
            .datagram_receive_buffer_size(None)
            .build();
        let mut reports = NetReportConfig::default();
        // It would call port 80 of whoever owns the server's name.
        reports.captive_portal_check = false;
        let (url, udp_key) = (self.relay_url(0)?, UdpKey::new(admission));
        let mut builder = Endpoint::builder(presets::Empty)
            .crypto_provider(provider())
            .secret_key(key)
            .alpns(vec![alpn_for_nobody()])
            .relay_mode(RelayMode::Custom(RelayMap::from_iter([self.relay_at(&url, admission)])))
            .ca_tls_config(trust(&self.addr, Some(udp_key.clone())))
            .dns_resolver(DnsResolver::custom(SystemDns))
            .net_report_config(reports)
            .transport_config(quic);
        if relay_only {
            builder = builder.clear_ip_transports();
        }
        if relay_only || !self.map_ports.load(Relaxed) {
            builder = builder.portmapper_config(PortmapperConfig::Disabled);
        }
        let endpoint = builder.bind().await.map_err(|e| Error::Local(e.to_string()))?;
        Ok((endpoint.clone(), RelayLink { endpoint, url, nth: 0, udp_key }))
    }
}

enum Failure {
    Clock(u64),
    Other(Error),
}

impl From<Error> for Failure {
    fn from(e: Error) -> Self {
        Failure::Other(e)
    }
}

impl From<Failure> for Error {
    fn from(f: Failure) -> Self {
        match f {
            Failure::Clock(_) => Error::ServerUnreachable,
            Failure::Other(e) => e,
        }
    }
}

fn unreachable(e: reqwest::Error) -> Error {
    tracing::debug!("lilypad server: {e:?}");
    let mut cause: Option<&(dyn std::error::Error + 'static)> = Some(&e);
    while let Some(e) = cause {
        if matches!(e.downcast_ref(), Some(rustls::Error::InvalidCertificate(_))) {
            return Error::ServerNotTrusted;
        }
        // `io::Error::source` skips the error it was made from.
        let inner = e.downcast_ref::<io::Error>().and_then(|e| e.get_ref());
        cause = inner.map(|e| e as _).or_else(|| e.source());
    }
    Error::ServerUnreachable
}

#[cfg(test)]
mod tests {
    use super::*;
    use iroh::{
        EndpointAddr,
        endpoint::{ConnectError, ConnectOptions, ConnectingError, ConnectionError, TransportErrorCode},
    };

    fn admission(key: &SecretKey) -> Admission {
        Admission { token: "t".into(), udp_port: 1, udp_key: key.public() }
    }

    #[test]
    fn relay_urls_differ_only_for_iroh() {
        for host in ["lily.example.net", "192.0.2.1", "[2001:db8::1]"] {
            let directory = Directory::new(format!("{host}:1234").parse().unwrap()).unwrap();
            let urls = [0, 1, 2].map(|n| directory.relay_url(n).unwrap());
            assert!(urls[0] != urls[1] && urls[1] != urls[2]);
            for url in &urls {
                assert_eq!(url.join("relay").unwrap().as_str(), format!("https://{host}:1234/relay"));
                assert_eq!(url.join("ping").unwrap().as_str(), format!("https://{host}:1234/ping"));
                assert_eq!(url.signature_canonical(), urls[0].signature_canonical());
            }
        }
    }

    #[test]
    fn the_key_for_udp_may_change() {
        let (old, new) = (SecretKey::generate(), SecretKey::generate());
        let key = UdpKey::new(&admission(&old));
        let seen_by_iroh = key.clone();
        key.learn(&admission(&new));
        assert!(seen_by_iroh.is(new.public().as_bytes()) && !seen_by_iroh.is(old.public().as_bytes()));
    }

    /// Somebody may know the key of a dedicated server and be quicker than its first code.
    #[tokio::test]
    async fn the_door_is_closed_at_first() {
        // There is no server: this is about what the endpoint does by itself.
        let directory = Directory::new("127.0.0.1:1".parse().unwrap()).unwrap();
        directory.map_ports.store(false, Relaxed);
        let any = admission(&SecretKey::generate());
        let make = || directory.endpoint(SecretKey::generate(), &any, false);
        let (host, _) = make().await.unwrap();
        let port = host.bound_sockets().iter().find(|a| a.is_ipv4()).unwrap().port();
        let addr = EndpointAddr::new(host.id()).with_ip_addr((Ipv4Addr::LOCALHOST, port).into());
        let id = host.id();
        tokio::spawn(async move {
            while let Some(incoming) = host.accept().await {
                tokio::spawn(async move { incoming.await.map(drop) });
            }
        });
        let guess = Code::from_hash(&[1; 32]);
        for offers in [
            vec![OLD_ALPN.to_vec(), OLD_ALPN_RELAY_ONLY.to_vec()],
            vec![alpn(&id, false, &guess), alpn(&id, true, &guess)],
            vec![alpn_for_nobody()],
        ] {
            let (guest, _) = make().await.unwrap();
            let options = ConnectOptions::new().with_additional_alpns(offers[1..].to_vec());
            let attempt =
                async { Ok(guest.connect_with_opts(addr.clone(), &offers[0], options).await?.await?) };
            let attempt = attempt.await;
            let Err(ConnectError::Connecting { source, .. }) = attempt else { panic!("{attempt:?}") };
            let ConnectingError::ConnectionError { source, .. } = source else { panic!("{source:?}") };
            // `no_application_protocol`
            let mute = matches!(&source, ConnectionError::ConnectionClosed(c) if c.error_code == TransportErrorCode::crypto(120));
            assert!(mute, "{source:?}");
        }
    }
}
