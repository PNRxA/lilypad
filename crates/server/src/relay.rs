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
    net::{IpAddr, Ipv4Addr},
    num::NonZeroU32,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{net::TcpListener, time::timeout};

/// Bytes per second.
#[derive(Clone, Copy, Debug)]
pub struct Budget {
    pub total: u32,
    pub each: u32,
}

/// Set by us on every request to the relay, because this is all of it that the doorman sees.
pub const FROM: &str = "x-lilypad-from";

/// Lets in those with a token from the directory.
pub struct Doorman {
    pub directory: Arc<Directory>,
    slots: Slots,
    open: Mutex<HashMap<ConnectionId, Slot>>,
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
        let from = request.headers().get(FROM).and_then(|v| v.to_str().ok()?.parse().ok());
        let Some(slot) = self.slots.take(from.unwrap_or(IpAddr::V4(Ipv4Addr::LOCALHOST))) else {
            return deny("full");
        };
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
}

fn limit(bytes: u32) -> ClientRateLimit {
    // Never so little that the relay refuses it, nor that a game cannot say anything.
    ClientRateLimit::new(NonZeroU32::new(bytes.max(4096)).unwrap_or(NonZeroU32::MAX))
}

impl Relay {
    pub fn new(directory: Arc<Directory>, slots: Slots, budget: Budget) -> Result<Relay> {
        let doorman = Arc::new(Doorman { directory, slots, open: Mutex::default() });
        let metrics = Arc::new(Metrics::default());
        let service = RelayService::builder()
            .access(doorman.clone())
            .metrics(metrics.clone())
            // The default has room for a million keys.
            .key_cache(KeyCache::new(4096))
            .client_rx_ratelimit(limit(budget.each))
            .build()?;
        Ok(Relay { service, doorman, metrics, budget })
    }

    /// iroh limits single connections. This keeps the sum within the budget by lowering that limit for
    /// everyone while there is too much traffic; quiet connections do not notice.
    pub async fn stay_within_budget(&self) {
        let Budget { total, each } = self.budget;
        let mut now = each;
        let mut before = self.metrics.bytes_recv.get();
        loop {
            tokio::time::sleep(Duration::from_secs(1)).await;
            let bytes = self.metrics.bytes_recv.get();
            let rate = (bytes - before).max(1);
            before = bytes;
            // What would have fitted. Upwards only step by step, and an equal share is always allowed.
            let fits = now as u64 * total as u64 / rate;
            let share = total / self.doorman.count().max(1) as u32;
            let next = (fits.min(now as u64 * 5 / 4) as u32).clamp(share.min(each), each);
            if next != now {
                self.service.set_client_rate_limit(Some(limit(next)));
                now = next;
            }
        }
    }

    /// Goes in like a guest and asks for a sign of life.
    pub async fn check(&self) -> Result<()> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let url: iroh::RelayUrl = format!("http://{}", listener.local_addr()?).parse()?;
        let key = SecretKey::generate();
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
