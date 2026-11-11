use std::net::Ipv4Addr;
use async_trait::async_trait;
use tokio::sync::{mpsc, Mutex};
use virtual_network_core::RECV_BUFFER_SIZE;

pub struct PeerLink {
    name: String,
    virtual_ipv4: Ipv4Addr,
    outbound_tx: mpsc::Sender<Vec<u8>>,
    inbound_rx: Mutex<mpsc::Receiver<Vec<u8>>>,
}

impl PeerLink {
    pub fn new(
        name: String,
        virtual_ipv4: Ipv4Addr,
        outbound_tx: mpsc::Sender<Vec<u8>>,
        inbound_rx: mpsc::Receiver<Vec<u8>>,
    ) -> Self {
        Self {
            name,
            virtual_ipv4,
            outbound_tx,
            inbound_rx: Mutex::new(inbound_rx),
        }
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

    async fn send_packet(&self, _packet: &[u8]) -> anyhow::Result<()> {
        todo!()
    }

    async fn recv_packet(&self, _buf: &mut [u8; RECV_BUFFER_SIZE]) -> anyhow::Result<usize> {
        todo!()
    }
}
