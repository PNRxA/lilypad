//! Talking to the lilypad server: trust, requests, and an iroh endpoint that uses nothing else.

use crate::{Error, wire::*};
use iroh::{
    Endpoint, RelayConfig, RelayMap, RelayMode, RelayUrl, SecretKey,
    dns::{BoxIter, DnsError, DnsResolver, Resolver, TxtRecordData},
    endpoint::{NetReportConfig, PortmapperConfig, QuicTransportConfig, VarInt, presets},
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
        Arc,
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
    web: Option<Arc<dyn ServerCertVerifier>>,
    algorithms: WebPkiSupportedAlgorithms,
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
        if key_of(cert).is_some_and(|k| self.keys.contains(&k)) {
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

fn trust(addr: &ServerAddr, also: Option<[u8; 32]>) -> CaTlsConfig {
    let keys: Vec<_> = addr.pins.iter().copied().chain(also).collect();
    let web = addr.pins.is_empty();
    CaTlsConfig::custom_server_cert_verifier(Arc::new(move |provider: Arc<CryptoProvider>| {
        let algorithms = provider.signature_verification_algorithms;
        let web = web.then(|| CaTlsConfig::embedded().server_cert_verifier(provider)).transpose()?;
        Ok(Arc::new(Trust { keys: keys.clone(), web, algorithms }))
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

    /// Where the relay is, as seen from here, and the way in.
    pub fn relay(&self, admission: &Admission) -> Result<Arc<RelayConfig>, Error> {
        let url = format!("https://{}:{}", self.addr.host, self.addr.port);
        let url: RelayUrl = url.parse().map_err(|_| Error::BadServerAddress)?;
        let quic = RelayQuicConfig::new(admission.udp_port);
        Ok(Arc::new(RelayConfig::new(url, Some(quic)).with_auth_token(&admission.token)))
    }

    /// An endpoint that knows no server but ours. Nobody can connect to it yet.
    pub async fn endpoint(
        &self,
        key: SecretKey,
        admission: &Admission,
        relay_only: bool,
    ) -> Result<Endpoint, Error> {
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
        let mut builder = Endpoint::builder(presets::Empty)
            .crypto_provider(provider())
            .secret_key(key)
            .alpns(vec![alpn_for_nobody()])
            .relay_mode(RelayMode::Custom(RelayMap::from_iter([self.relay(admission)?])))
            .ca_tls_config(trust(&self.addr, Some(*admission.udp_key.as_bytes())))
            .dns_resolver(DnsResolver::custom(SystemDns))
            .net_report_config(reports)
            .transport_config(quic);
        if relay_only {
            builder = builder.clear_ip_transports();
        }
        if relay_only || !self.map_ports.load(Relaxed) {
            builder = builder.portmapper_config(PortmapperConfig::Disabled);
        }
        builder.bind().await.map_err(|e| Error::Local(e.to_string()))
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
