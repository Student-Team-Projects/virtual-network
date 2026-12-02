use libp2p::core::{Endpoint, transport::PortUse};
use libp2p::kad::store::RecordStore;
use libp2p::kad::{Config, Mode};
use libp2p::multihash::Multihash;
use libp2p::swarm::{
    ConnectionDenied, ConnectionId, FromSwarm, NetworkBehaviour, THandler, THandlerInEvent,
    THandlerOutEvent, ToSwarm,
};
use libp2p::{
    Multiaddr, PeerId, StreamProtocol,
    kad::{self, QueryId, RecordKey, store::MemoryStore},
    multiaddr::Protocol,
};
use sha2::{Digest, Sha256};
use std::collections::HashSet;
use std::task::{Context, Poll};
use std::time::Duration;
use tracing::debug;

const AMINO_BOOTSTRAP_NODES: &[&str] = &[
    "/dnsaddr/bootstrap.libp2p.io/p2p/QmNnooDu7bfjPFoTZYxMNLWUQJyrVwtbZg5gBMjTezGAJN",
    "/dnsaddr/bootstrap.libp2p.io/p2p/QmQCU2EcMqAqQPR2i9bChDtGNJchTbq5TbXJJ16u19uLTa",
    "/dnsaddr/bootstrap.libp2p.io/p2p/QmbLHAnMoJPWSCR5Zhtx6BHJX9KiKNN6tpvbUcqanj75Nb",
    "/dnsaddr/bootstrap.libp2p.io/p2p/QmcZf59bWwK5XFi76CZX8cbJ4BhTzzA3gU1ZjYZcYW3dwt",
    "/dnsaddr/va1.bootstrap.libp2p.io/p2p/12D3KooWKnDdG3iXw9eTFijk3EWSunZcFi54Zka4wmtqtt6rPxc8",
    "/ip4/104.131.131.82/tcp/4001/p2p/QmaCpDMGvV2BGHeYERUEnRQAwe3N8SzbUtfsmvsqQLuvuJ",
    "/ip4/104.131.131.82/udp/4001/quic-v1/p2p/QmaCpDMGvV2BGHeYERUEnRQAwe3N8SzbUtfsmvsqQLuvuJ",
];

fn try_parse_multiaddr(addr: &str) -> Option<(PeerId, Multiaddr)> {
    let addr = addr.parse::<Multiaddr>().ok()?;
    let Some(Protocol::P2p(peer_id)) = addr.iter().last() else {
        return None;
    };
    Some((peer_id, addr))
}

#[derive(Debug)]
pub enum DhtEvent {
    BootstrapCompleted,
    BootstrapFailed(String),
    ProvidersFound { key: Vec<u8>, providers: HashSet<PeerId> },
    ProvideSuccess { key: Vec<u8> },
    RoutingUpdated { peer: PeerId, addresses: Vec<Multiaddr> },
}

const SHA2_256_MULTIHASH_CODE: u64 = 0x12;
const NETWORK_ID_PREFIX: &[u8] = b"tcsuj-virtual-network/amino-dht-network-id:";

pub struct DhtBehaviour {
    kademlia: kad::Behaviour<MemoryStore>,
    network_multihash: Multihash<64>,
}

impl DhtBehaviour {
    fn add_bootstrap_nodes<TStore: RecordStore + Send + 'static>(
        kademlia: &mut kad::Behaviour<TStore>,
    ) {
        AMINO_BOOTSTRAP_NODES.iter().filter_map(|addr| try_parse_multiaddr(addr)).for_each(
            |(peer_id, addr)| {
                debug!(%addr, %peer_id, "Added Amino DHT bootstrap node");
                kademlia.add_address(&peer_id, addr);
            },
        );
    }

    fn network_multihash(network_id: &str) -> Multihash<64> {
        let mut hasher = Sha256::new();
        hasher.update(NETWORK_ID_PREFIX);
        hasher.update(network_id.as_bytes());
        let digest = hasher.finalize();

        Multihash::<64>::wrap(SHA2_256_MULTIHASH_CODE, &digest)
            .expect("SHA-256 digest should fit in 64-byte multihash")
    }

    pub fn new(peer_id: PeerId, network_id: &str) -> Self {
        let mut config = Config::new(StreamProtocol::new("/ipfs/kad/1.0.0"));
        config.set_provider_publication_interval(Some(Duration::from_mins(30)));
        let store = MemoryStore::new(peer_id.clone());

        let mut kademlia = kad::Behaviour::with_config(peer_id, store, config);
        kademlia.set_mode(Some(Mode::Client));

        Self::add_bootstrap_nodes(&mut kademlia);

        let network_multihash = Self::network_multihash(network_id);

        Self { kademlia, network_multihash }
    }

    /// Seeds Kademlia with public Amino bootstrap nodes and triggers routing table population.
    pub fn bootstrap(&mut self) -> anyhow::Result<()> {
        self.kademlia.bootstrap()?;
        Ok(())
    }

    /// Publishes this node as a provider for an arbitrary key
    fn provide(&mut self, key: RecordKey) -> anyhow::Result<QueryId> {
        Ok(self.kademlia.start_providing(key)?)
    }

    /// Queries the DHT for providers of an arbitrary key
    fn find_providers(&mut self, _key: RecordKey) -> anyhow::Result<QueryId> {
        todo!()
    }

    /// Translate a raw Kademlia event into `DhtEvent`
    pub fn handle_event(&mut self, event: kad::Event) -> Option<DhtEvent> {
        match event {
            kad::Event::RoutingUpdated { peer, addresses, .. } => {
                Some(DhtEvent::RoutingUpdated { peer, addresses: addresses.into_vec() })
            }
            kad::Event::OutboundQueryProgressed {
                result: kad::QueryResult::Bootstrap(res),
                ..
            } => match res {
                Ok(result) => {
                    if result.num_remaining == 0 {
                        Some(DhtEvent::BootstrapCompleted)
                    } else {
                        None
                    }
                }
                Err(err) => Some(DhtEvent::BootstrapFailed(format!("{err:?}"))),
            },
            kad::Event::OutboundQueryProgressed {
                result:
                    kad::QueryResult::GetProviders(Ok(kad::GetProvidersOk::FoundProviders {
                        key,
                        providers,
                        ..
                    })),
                ..
            } => Some(DhtEvent::ProvidersFound { key: key.to_vec(), providers }),
            kad::Event::OutboundQueryProgressed {
                result: kad::QueryResult::StartProviding(Ok(kad::AddProviderOk { key })),
                ..
            } => Some(DhtEvent::ProvideSuccess { key: key.to_vec() }),
            _ => None,
        }
    }
}

impl NetworkBehaviour for DhtBehaviour {
    type ConnectionHandler = <kad::Behaviour<MemoryStore> as NetworkBehaviour>::ConnectionHandler;
    type ToSwarm = DhtEvent;

    fn handle_pending_inbound_connection(
        &mut self,
        connection_id: ConnectionId,
        local_addr: &Multiaddr,
        remote_addr: &Multiaddr,
    ) -> Result<(), ConnectionDenied> {
        self.kademlia.handle_pending_inbound_connection(connection_id, local_addr, remote_addr)
    }

    fn handle_pending_outbound_connection(
        &mut self,
        connection_id: ConnectionId,
        maybe_peer: Option<PeerId>,
        addresses: &[Multiaddr],
        effective_role: Endpoint,
    ) -> Result<Vec<Multiaddr>, ConnectionDenied> {
        self.kademlia.handle_pending_outbound_connection(
            connection_id,
            maybe_peer,
            addresses,
            effective_role,
        )
    }

    fn handle_established_inbound_connection(
        &mut self,
        connection_id: ConnectionId,
        peer: PeerId,
        local_addr: &Multiaddr,
        remote_addr: &Multiaddr,
    ) -> Result<THandler<Self>, ConnectionDenied> {
        self.kademlia.handle_established_inbound_connection(
            connection_id,
            peer,
            local_addr,
            remote_addr,
        )
    }

    fn handle_established_outbound_connection(
        &mut self,
        connection_id: ConnectionId,
        peer: PeerId,
        addr: &Multiaddr,
        role_override: Endpoint,
        port_use: PortUse,
    ) -> Result<THandler<Self>, ConnectionDenied> {
        self.kademlia.handle_established_outbound_connection(
            connection_id,
            peer,
            addr,
            role_override,
            port_use,
        )
    }

    fn on_swarm_event(&mut self, event: FromSwarm) {
        self.kademlia.on_swarm_event(event);
    }

    fn on_connection_handler_event(
        &mut self,
        peer_id: PeerId,
        connection_id: ConnectionId,
        event: THandlerOutEvent<Self>,
    ) {
        self.kademlia.on_connection_handler_event(peer_id, connection_id, event);
    }

    fn poll(
        &mut self,
        cx: &mut Context<'_>,
    ) -> Poll<ToSwarm<Self::ToSwarm, THandlerInEvent<Self>>> {
        loop {
            match self.kademlia.poll(cx) {
                Poll::Pending => return Poll::Pending,
                Poll::Ready(ToSwarm::GenerateEvent(kad_event)) => {
                    if let Some(dht_event) = self.handle_event(kad_event) {
                        return Poll::Ready(ToSwarm::GenerateEvent(dht_event));
                    }
                }
                Poll::Ready(other) => {
                    return Poll::Ready(
                        other.map_out(|_| unreachable!("Handled by another match arm")),
                    );
                }
            }
        }
    }
}
