use anyhow::Context;
use async_trait::async_trait;
use std::net::Ipv4Addr;
use tokio::sync::{Mutex, mpsc};
use tracing::warn;
use virtual_network_core::RECV_BUFFER_SIZE;

use super::MAX_PACKET_LEN;

/// A tunnel to an authenticated peer, as the router sees it. Packets go through channels to the
/// tunnel's task, which owns the libp2p stream, and the link fails once that task stops.
///
/// Only tunnels create links, so every packet in `inbound_rx` was read from a stream with the
/// tunnel's length limit.
pub struct PeerLink {
    name: String,
    virtual_ipv4: Ipv4Addr,
    outbound_tx: mpsc::Sender<Vec<u8>>,
    inbound_rx: Mutex<mpsc::Receiver<Vec<u8>>>,
}

impl PeerLink {
    pub(super) fn new(
        name: String,
        virtual_ipv4: Ipv4Addr,
        outbound_tx: mpsc::Sender<Vec<u8>>,
        inbound_rx: mpsc::Receiver<Vec<u8>>,
    ) -> Self {
        Self { name, virtual_ipv4, outbound_tx, inbound_rx: Mutex::new(inbound_rx) }
    }
}

#[async_trait]
impl virtual_network_core::mesh::PeerLink for PeerLink {
    fn virtual_ipv4(&self) -> Ipv4Addr {
        self.virtual_ipv4
    }

    fn name(&self) -> String {
        self.name.clone()
    }

    /// Fails only once the tunnel is closed. Packets that are too large for the tunnel are
    /// dropped instead.
    async fn send_packet(&self, packet: &[u8]) -> anyhow::Result<()> {
        if packet.len() > MAX_PACKET_LEN {
            warn!(len = packet.len(), "Dropping a packet too large for the tunnel");
            return Ok(());
        }

        self.outbound_tx.send(packet.to_vec()).await.ok().context("tunnel to the peer is closed")
    }

    async fn recv_packet(&self, buf: &mut [u8; RECV_BUFFER_SIZE]) -> anyhow::Result<usize> {
        let packet =
            self.inbound_rx.lock().await.recv().await.context("tunnel to the peer is closed")?;

        // Tunnels reject frames longer than `MAX_PACKET_LEN`, which is `RECV_BUFFER_SIZE`.
        debug_assert!(packet.len() <= buf.len());
        buf[..packet.len()].copy_from_slice(&packet);
        Ok(packet.len())
    }
}
