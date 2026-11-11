use libp2p::{
    Multiaddr, PeerId,
    kad::{self, QueryId, RecordKey, store::MemoryStore},
    multiaddr::Protocol,
};
use std::collections::HashSet;

const AMINO_BOOTSTRAP_NODES: &[&str] = &[
    "/dnsaddr/bootstrap.libp2p.io/p2p/QmNnooDu7bfjPFoTZYxMNLWUQJyrVwtbZg5gBMjTezGAJN",
    "/dnsaddr/bootstrap.libp2p.io/p2p/QmQCU2EcMqAqQPR2i9bChDtGNJchTbq5TbXJJ16u19uLTa",
    "/dnsaddr/bootstrap.libp2p.io/p2p/QmbLHAnMoJPWSCR5Zhtx6BHJX9KiKNN6tpvbUcqanj75Nb",
    "/dnsaddr/bootstrap.libp2p.io/p2p/QmcZf59bWwK5XFi76CZX8cbJ4BhTzzA3gU1ZjYZcYW3dwt",
    "/dnsaddr/va1.bootstrap.libp2p.io/p2p/12D3KooWKnDdG3iXw9eTFijk3EWSunZcFi54Zka4wmtqtt6rPxc8",
    "/ip4/104.131.131.82/tcp/4001/p2p/QmaCpDMGvV2BGHeYERUEnRQAwe3N8SzbUtfsmvsqQLuvuJ",
    "/ip4/104.131.131.82/udp/4001/quic-v1/p2p/QmaCpDMGvV2BGHeYERUEnRQAwe3N8SzbUtfsmvsqQLuvuJ",
];

fn try_parse_multiaddr(addr: &&str) -> Option<(PeerId, Multiaddr)> {
    let addr = addr.parse::<Multiaddr>().ok()?;
    let Some(Protocol::P2p(peer_id)) = addr.iter().last() else {
        return None;
    };
    Some((peer_id, addr))
}

pub enum DhtEvent {
    BootstrapCompleted,
    BootstrapFailed(String),
    ProvidersFound {
        key: Vec<u8>,
        providers: HashSet<PeerId>,
    },
    ProvideSuccess {
        key: Vec<u8>,
    },
    RoutingUpdated {
        peer: PeerId,
        addresses: Vec<Multiaddr>,
    },
}

pub struct AminoDht {
    bootstrapped: bool,
}

impl AminoDht {
    pub fn new() -> Self {
        Self {
            bootstrapped: false,
        }
    }

    /// Seeds Kademlia with public Amino bootstrap nodes and triggers routing table population.
    pub fn bootstrap(&mut self, kademlia: &mut kad::Behaviour<MemoryStore>) -> anyhow::Result<()> {
        AMINO_BOOTSTRAP_NODES
            .iter()
            .filter_map(|addr| try_parse_multiaddr(addr))
            .for_each(|(peer_id, addr)| {
                kademlia.add_address(&peer_id, addr);
            });
        kademlia.bootstrap()?;
        Ok(())
    }

    /// Publishes this node as a provider for an arbitrary key
    pub fn provide(
        &mut self,
        _kademlia: &mut kad::Behaviour<MemoryStore>,
        _key: RecordKey,
    ) -> anyhow::Result<QueryId> {
        todo!()
    }

    /// Queries the DHT for providers of an arbitrary key
    pub fn find_providers(
        &mut self,
        _kademlia: &mut kad::Behaviour<MemoryStore>,
        _key: RecordKey,
    ) -> anyhow::Result<QueryId> {
        todo!()
    }

    /// Translate a raw Kademlia event into `DhtEvent`
    pub fn handle_event(&mut self, event: kad::Event) -> Option<DhtEvent> {
        match event {
            kad::Event::RoutingUpdated {
                peer, addresses, ..
            } => Some(DhtEvent::RoutingUpdated {
                peer,
                addresses: addresses.into_vec(),
            }),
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
            } => Some(DhtEvent::ProvidersFound {
                key: key.to_vec(),
                providers,
            }),
            kad::Event::OutboundQueryProgressed {
                result: kad::QueryResult::StartProviding(Ok(kad::AddProviderOk { key })),
                ..
            } => Some(DhtEvent::ProvideSuccess { key: key.to_vec() }),
            _ => None,
        }
    }
}
