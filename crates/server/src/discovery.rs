//! QUIC address discovery: tells endpoints which address and port their router gives them. The same service as
//! iroh-relay's, with limits on who may keep how many connections.

use crate::limits::Slots;
use anyhow::Result;
use iroh_relay::quic::ALPN_QUIC_ADDR_DISC;
use noq::{Endpoint, ServerConfig, crypto::rustls::QuicServerConfig};
use std::{net::SocketAddr, sync::Arc, time::Duration};

pub fn listen(addr: SocketAddr, mut tls: rustls::ServerConfig, slots: Slots) -> Result<Endpoint> {
    tls.alpn_protocols = vec![ALPN_QUIC_ADDR_DISC.to_vec()];
    let mut config = ServerConfig::with_crypto(Arc::new(QuicServerConfig::try_from(tls)?));
    config.max_incoming(1024).incoming_buffer_size(4096).incoming_buffer_size_total(1 << 20);
    let mut transport = noq::TransportConfig::default();
    transport
        .max_concurrent_uni_streams(0_u8.into())
        .max_concurrent_bidi_streams(0_u8.into())
        .datagram_receive_buffer_size(None)
        .max_idle_timeout(Some(Duration::from_secs(60).try_into()?))
        .send_observed_address_reports(true);
    config.transport_config(Arc::new(transport));
    let endpoint = crate::bind(addr, |addr| Endpoint::server(config.clone(), addr))?;
    tokio::spawn(answer(endpoint.clone(), slots));
    Ok(endpoint)
}

async fn answer(endpoint: Endpoint, slots: Slots) {
    while let Some(incoming) = endpoint.accept().await {
        // Whoever comes first has to show that the address is theirs, or others could use it up.
        if !incoming.remote_address_validated() {
            let _ = incoming.retry();
            continue;
        }
        let Some(slot) = slots.take(incoming.remote_address().ip()) else {
            incoming.refuse();
            continue;
        };
        tokio::spawn(async move {
            let _slot = slot;
            if let Ok(connection) = incoming.await {
                connection.closed().await;
            }
        });
    }
}
