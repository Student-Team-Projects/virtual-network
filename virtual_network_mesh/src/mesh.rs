use libp2p::identity::Keypair;
use libp2p::{
    Swarm, SwarmBuilder,
    futures::StreamExt,
    identify,
    multiaddr::{Multiaddr, Protocol},
    noise, ping,
    swarm::{NetworkBehaviour, SwarmEvent},
    tcp, yamux,
};
use std::net::{Ipv4Addr, Ipv6Addr};
use tokio::sync::{mpsc, oneshot};
use virtual_network_core::mesh::{MeshConfig, MeshEvent};

use crate::discovery::PeerDiscovery;
use crate::link::PeerLink;

#[derive(NetworkBehaviour)]
struct MeshBehaviour {
    identify: identify::Behaviour,
    ping: ping::Behaviour,
}

/// A joined network. Dropping it leaves the network.
pub struct Mesh {
    /// Tells the background task to leave the network and close all peer links.
    shutdown: Option<oneshot::Sender<()>>,
}

impl Mesh {
    fn build_network_behaviour(keypair: &Keypair) -> MeshBehaviour {
        let peer_id = keypair.public().to_peer_id();

        let identify_config =
            // TODO: Review `protocol_version` here:
            identify::Config::new("/virtual-network/1.0.0".to_string(), keypair.public())
              // Avoid sharing own addresses to unauthenticated peers
              .with_hide_listen_addrs(true);
        let identify = identify::Behaviour::new(identify_config);
        let ping = ping::Behaviour::new(ping::Config::default());

        MeshBehaviour { identify, ping }
    }

    fn new_swarm() -> anyhow::Result<Swarm<MeshBehaviour>> {
        let mut swarm = SwarmBuilder::with_new_identity()
            .with_tokio()
            .with_tcp(
                tcp::Config::default(),
                noise::Config::new,
                yamux::Config::default,
            )?
            .with_quic()
            .with_dns()?
            // .with_relay_client(noise::Config::new, yamux::Config::default)?
            .with_behaviour(|keypair| Self::build_network_behaviour(keypair))?
            .build();

        let ipv4_quic = Multiaddr::empty()
            .with(Protocol::Ip4(Ipv4Addr::UNSPECIFIED))
            .with(Protocol::Udp(0))
            .with(Protocol::QuicV1);

        let ipv6_quic = Multiaddr::empty()
            .with(Protocol::Ip6(Ipv6Addr::UNSPECIFIED))
            .with(Protocol::Udp(0))
            .with(Protocol::QuicV1);

        let ipv4_tcp = Multiaddr::empty()
            .with(Protocol::Ip4(Ipv4Addr::UNSPECIFIED))
            .with(Protocol::Tcp(0));

        let ipv6_tcp = Multiaddr::empty()
            .with(Protocol::Ip6(Ipv6Addr::UNSPECIFIED))
            .with(Protocol::Tcp(0));

        swarm.listen_on(ipv4_quic)?;
        swarm.listen_on(ipv6_quic)?;
        swarm.listen_on(ipv4_tcp)?;
        swarm.listen_on(ipv6_tcp)?;

        Ok(swarm)
    }
}

impl virtual_network_core::mesh::Mesh for Mesh {
    type MeshPeerLink = PeerLink;

    fn join(config: MeshConfig) -> anyhow::Result<(Self, mpsc::Receiver<MeshEvent<PeerLink>>)> {
        let mut swarm = Self::new_swarm()?;

        // FIXME: Use proper logging
        println!("My peer ID is: {}", swarm.local_peer_id());

        let (shutdown_tx, mut shutdown_rx) = oneshot::channel();
        let (event_tx, event_rx) = mpsc::channel(64);

        let mut _peer_discovery = PeerDiscovery::new(&config.secret);

        // FIXME: Use proper logging
        tokio::spawn(async move {
            let _event_tx = event_tx;
            loop {
                tokio::select! {
                    _ = &mut shutdown_rx => {
                        println!("Shutting down mesh swarm loop");
                        break;
                    }
                    event = swarm.select_next_some() => {
                        match event {
                            SwarmEvent::NewListenAddr { address, .. } => {
                                println!("[Swarm] Listening on: {address}");
                            }

                            SwarmEvent::ConnectionEstablished { peer_id, endpoint, .. } => {
                                println!("[Swarm] Connected to peer: {peer_id} at {:?}", endpoint.get_remote_address());
                            }

                            SwarmEvent::OutgoingConnectionError { peer_id, error, .. } => {
                                println!("[Swarm] Outgoing connection error to {peer_id:?}: {error}");
                            }

                            SwarmEvent::ExternalAddrConfirmed { address } => {
                                println!("[Swarm] Confirmed external address: {address}");
                            }

                            _ => {}
                        }
                    }
                }
            }
        });

        Ok((
            Mesh {
                shutdown: Some(shutdown_tx),
            },
            event_rx,
        ))
    }
}

impl Drop for Mesh {
    fn drop(&mut self) {
        // `Drop` can't be async, so this only signals the background task, which then leaves
        // the network on its own.
        if let Some(shutdown) = self.shutdown.take() {
            let _ = shutdown.send(());
        }
    }
}
