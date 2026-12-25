//! iroh's relay, for our guests only and within a budget.

use crate::{
    directory::Directory,
    limits::{Slot, Slots, lock},
};
use anyhow::{Context, Result, ensure};
use futures_util::{SinkExt, StreamExt};
use iroh::{EndpointId, SecretKey, dns::DnsResolver};
use iroh_relay::{
    KeyCache,
    client::ClientBuilder,
    protos::relay::{ClientToRelayMsg, RelayToClientMsg},
    server::{
        Access, AccessControl, ClientRateLimit, ClientRequest, ConnectionId, Metrics,
        http_server::RelayService,
    },
    tls::{CaTlsConfig, default_provider},
};
use std::{
    collections::HashMap,
    net::IpAddr,
    num::NonZeroU32,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU32, Ordering::Relaxed},
    },
    time::Duration,
};
use tokio::{net::TcpListener, time::timeout};

/// Bytes per second.
#[derive(Clone, Copy, Debug)]
pub struct Budget {
    pub total: u32,
    pub each: u32,
}

/// What every connection may always send: never so little that the relay refuses it, nor that a game cannot say
/// anything.
const FLOOR: u32 = 4096;
/// What comes in with each packet, besides what iroh counts: type, receiver, ECN and size of segments (1 + 32 + 1 +
/// 2), the header of a WebSocket frame from a client (2, 2 for the length, 4 for the mask), and a TLS record (5 for
/// the header, 1 for the type, 16 for the tag).
const PACKET: u64 = 36 + 8 + 22;
/// A ping is a type and 8 bytes, in a frame that needs no more room for the length.
const PING: u64 = 9 + 6 + 22;

impl Budget {
    /// With more connections than this, what each may always send would be more than the total.
    pub(crate) fn connections(&self) -> usize {
        (self.total / FLOOR).max(1) as usize
    }

    /// The next limit for each connection, if so many bytes came in within a second with the one of now.
    fn adjust(&self, now: u32, bytes: u64, connections: usize) -> u32 {
        let each = self.each.max(FLOOR);
        let share = (self.total / connections.max(1) as u32).clamp(FLOOR, each);
        // What would have fitted. Upwards only step by step, and an equal share is always allowed.
        let fits = now as u64 * self.total as u64 / bytes.max(1);
        let next = fits.min(now as u64 * 5 / 4).clamp(share as u64, each as u64) as u32;
        // Not for a trifle: with every change iroh gives each connection a new bucket, and that is full.
        let small = next.abs_diff(now) < now / 10;
        if small && next != each && next != FLOOR { now } else { next }
    }
}

/// Set by us on every request to the relay, because this is all of it that the doorman sees.
pub const FROM: &str = "x-lilypad-from";

/// Lets in those with a token from the directory.
pub struct Doorman {
    pub directory: Arc<Directory>,
    slots: Slots,
    open: Mutex<HashMap<ConnectionId, Slot>>,
    /// Who the self-check comes as. The relay makes sure that visitors have the key, and nobody else has this one.
    own: EndpointId,
}

impl std::fmt::Debug for Doorman {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        f.write_str("Doorman")
    }
}

impl Doorman {
    pub fn count(&self) -> usize {
        lock(&self.open).len()
    }
    pub fn is_full(&self) -> bool {
        self.slots.is_full()
    }
}

impl AccessControl for Doorman {
    async fn on_connect(&self, request: &ClientRequest) -> Access {
        let deny = |why: &str| Access::Deny { reason: Some(why.into()) };
        if !self.directory.is_admitted(&request.endpoint_id(), request.auth_token().as_deref()) {
            tracing::debug!("relay: {} has no token", request.endpoint_id().fmt_short());
            return deny("not admitted");
        }
        // A full relay is not a broken one.
        if request.endpoint_id() == self.own {
            return Access::Allow;
        }
        let from = request.headers().get(FROM).and_then(|v| v.to_str().ok()?.parse::<IpAddr>().ok());
        let Some(from) = from else { return deny("not from outside") };
        let Some(slot) = self.slots.take(from) else { return deny("full") };
        lock(&self.open).insert(request.connection_id(), slot);
        Access::Allow
    }

    fn on_disconnect(&self, _: EndpointId, connection: ConnectionId) {
        lock(&self.open).remove(&connection);
    }
}

pub struct Relay {
    pub service: RelayService,
    pub doorman: Arc<Doorman>,
    metrics: Arc<Metrics>,
    budget: Budget,
    /// What each connection may send now, in bytes per second.
    now: AtomicU32,
    own: SecretKey,
}

fn limit(bytes: u32) -> ClientRateLimit {
    ClientRateLimit::new(NonZeroU32::new(bytes).unwrap_or(NonZeroU32::MIN))
}

impl Relay {
    pub fn new(directory: Arc<Directory>, slots: Slots, budget: Budget) -> Result<Relay> {
        let own = SecretKey::generate();
        let doorman = Arc::new(Doorman { directory, slots, open: Mutex::default(), own: own.public() });
        let now = budget.each.max(FLOOR);
        let metrics = Arc::new(Metrics::default());
        let service = RelayService::builder()
            .access(doorman.clone())
            .metrics(metrics.clone())
            // The default has room for a million keys.
            .key_cache(KeyCache::new(4096))
            .client_rx_ratelimit(limit(now))
            .build()?;
        Ok(Relay { service, doorman, metrics, budget, now: now.into(), own })
    }

    /// The limit for each connection, in bytes per second.
    pub fn limit(&self) -> u32 {
        self.now.load(Relaxed)
    }

    fn received(&self) -> u64 {
        let m = &self.metrics;
        m.bytes_recv.get() + m.send_packets_recv.get() * PACKET + m.got_ping.get() * PING
    }

    /// iroh limits single connections. This keeps the sum within the budget by lowering that limit for
    /// everyone while there is too much traffic; quiet connections do not notice.
    pub async fn stay_within_budget(&self) {
        let mut before = self.received();
        loop {
            tokio::time::sleep(Duration::from_secs(1)).await;
            let received = self.received();
            let (now, bytes) = (self.limit(), received.saturating_sub(before));
            before = received;
            let next = self.budget.adjust(now, bytes, self.doorman.count());
            if next != now {
                self.service.set_client_rate_limit(Some(limit(next)));
                self.now.store(next, Relaxed);
            }
        }
    }

    /// Goes in like a guest and asks for a sign of life. Takes nobody's place.
    pub async fn check(&self) -> Result<()> {
        self.visit(self.own.clone()).await
    }

    async fn visit(&self, key: SecretKey) -> Result<()> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let url: iroh::RelayUrl = format!("http://{}", listener.local_addr()?).parse()?;
        let token = self.doorman.directory.admit(key.public()).token;
        let serve = async {
            let (tcp, _) = listener.accept().await?;
            self.service.clone().handle_connection(tcp, None, Duration::from_secs(5)).await;
            std::future::pending::<Result<()>>().await
        };
        let ask = async {
            // Only there because the client wants one; the address is not a name.
            let dns = DnsResolver::builder().disable_fallback().build();
            let tls = CaTlsConfig::embedded().client_config(default_provider())?;
            let client = ClientBuilder::new(url, key, dns).tls_client_config(tls).auth_token(token);
            let mut client = client.connect().await?;
            client.send(ClientToRelayMsg::Ping(*b"lilypad?")).await?;
            while let Some(answer) = client.next().await {
                if let RelayToClientMsg::Pong(p) = answer? {
                    ensure!(&p == b"lilypad?");
                    return Ok(());
                }
            }
            anyhow::bail!("the relay hung up")
        };
        timeout(Duration::from_secs(5), async {
            tokio::select! { r = serve => r, r = ask => r }
        })
        .await
        .context("the relay does not answer")?
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Limits;

    #[tokio::test]
    async fn only_the_self_check_gets_into_a_full_relay() {
        let directory = Directory::new(&SecretKey::generate(), Limits::default(), 1, None).unwrap();
        let budget = Budget { total: 1 << 20, each: 1 << 20 };
        let relay = Relay::new(Arc::new(directory), Slots::new(0, 0), budget).unwrap();
        for _ in 0..2 {
            relay.check().await.unwrap();
        }
        assert_eq!(relay.doorman.count(), 0);
        assert!(relay.visit(SecretKey::generate()).await.is_err(), "it takes more than coming from here");
    }

    #[test]
    fn the_limit_follows_the_traffic_but_not_every_bit_of_it() {
        let (total, each) = (4_000_000, 1_000_000);
        let budget = Budget { total, each };
        assert_eq!(budget.connections(), 976);
        // Eight at full speed send twice as much as there may be.
        let next = budget.adjust(each, 8_000_000, 8);
        assert_eq!(next, each / 2);
        // A little more or less, or one more connection, changes nothing.
        for bytes in [3_800_000, 4_000_000, 4_300_000] {
            assert_eq!(budget.adjust(next, bytes, 8), next);
            assert_eq!(budget.adjust(next, bytes, 9), next);
        }
        // Step by step back up, and the last one is taken however small it is.
        assert_eq!(budget.adjust(next, 0, 8), next * 5 / 4);
        assert_eq!(budget.adjust(each - 1, 0, 8), each);
        // Down to the floor, and there it stays.
        assert_eq!(budget.adjust(FLOOR + 1, 9_000_000, 1000), FLOOR);
        assert_eq!(budget.adjust(FLOOR, 9_000_000, 1000), FLOOR);
        // Whatever somebody configures.
        let small = Budget { total: 100, each: 1 };
        assert_eq!((small.connections(), small.adjust(FLOOR, 1 << 40, 7)), (1, FLOOR));
    }
}
