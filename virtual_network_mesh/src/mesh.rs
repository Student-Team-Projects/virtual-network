use crate::dht::DhtBehaviour;
use crate::link::PeerLink;
use anyhow::bail;
use async_trait::async_trait;
use libp2p::core::transport::ListenerId;
use libp2p::identity::Keypair;
use libp2p::{
    PeerId, Swarm, SwarmBuilder,
    futures::StreamExt,
    identify,
    multiaddr::{Multiaddr, Protocol},
    noise, ping, relay,
    swarm::{NetworkBehaviour, SwarmEvent},
    tcp, yamux,
};
use std::collections::HashSet;
use std::net::{Ipv4Addr, Ipv6Addr};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tokio_util::sync::{CancellationToken, DropGuard};
use tracing::{debug, error, info, warn};
use virtual_network_core::mesh::{MeshConfig, MeshEvent};

const TARGET_RELAY_RESERVATIONS: usize = 2;

// FIXME: This function doesn't belong here and needs review
fn is_public_direct_addr(addr: &Multiaddr) -> bool {
    if addr.iter().any(|p| matches!(p, Protocol::P2pCircuit)) {
        return false;
    }
    match addr.iter().next() {
        Some(Protocol::Ip4(ip)) => {
            !ip.is_private() && !ip.is_loopback() && !ip.is_unspecified() && !ip.is_link_local()
        }
        Some(Protocol::Ip6(ip)) => {
            !ip.is_loopback()
                && !ip.is_unspecified()
                && !ip.is_unique_local()
                && !ip.is_unicast_link_local()
        }
        Some(Protocol::Dns(_) | Protocol::Dns4(_) | Protocol::Dns6(_) | Protocol::Dnsaddr(_)) => {
            true
        }
        _ => false,
    }
}

#[derive(NetworkBehaviour)]
struct MeshBehaviour {
    identify: identify::Behaviour,
    ping: ping::Behaviour,
    dht: DhtBehaviour,
    relay_client: relay::client::Behaviour,
}

/// A joined network. Call [`virtual_network_core::mesh::Mesh::leave`] for a graceful shutdown.
///
/// `Drop` can't be async, so dropping the mesh without calling `leave` still signals shutdown
/// in the background without waiting for the task to finish.
pub struct Mesh {
    /// Cancels the background swarm loop when dropped.
    _shutdown: DropGuard,
    /// Handle for the background swarm loop task.
    task: JoinHandle<()>,
}

impl Mesh {
    fn build_network_behaviour(
        keypair: &Keypair,
        relay_client: relay::client::Behaviour,
        network_id: &str,
    ) -> MeshBehaviour {
        let peer_id = keypair.public().to_peer_id();

        let identify_config =
            // TODO: Review `protocol_version` here:
            identify::Config::new("/virtual-network/1.0.0".to_string(), keypair.public())
                // Avoid sharing own addresses to unauthenticated peers
                // FIXME: This does not actually prevent sharing confirmed public addresses
                .with_hide_listen_addrs(true)
                .with_push_listen_addr_updates(true);
        let identify = identify::Behaviour::new(identify_config);
        let ping = ping::Behaviour::new(ping::Config::default());
        let dht = DhtBehaviour::new(peer_id, network_id);

        MeshBehaviour { identify, ping, dht, relay_client }
    }

    fn new_swarm(keypair: Keypair, network_id: &str) -> anyhow::Result<Swarm<MeshBehaviour>> {
        let mut swarm = SwarmBuilder::with_existing_identity(keypair)
            .with_tokio()
            .with_tcp(
                tcp::Config::default().nodelay(true),
                // `nodelay` avoids an extra Nagle's algorithm delay when small TCP packets are sent
                // over the virtual network tunel.
                // Host applications can still decide to use Nagle's algorithm in the tunneled TCP
                // connection.
                noise::Config::new,
                yamux::Config::default,
            )?
            .with_quic()
            .with_dns()?
            .with_relay_client(noise::Config::new, yamux::Config::default)?
            .with_behaviour(|keypair, relay_client| {
                Self::build_network_behaviour(keypair, relay_client, network_id)
            })?
            .build();

        let ipv4_quic = Multiaddr::empty()
            .with(Protocol::Ip4(Ipv4Addr::UNSPECIFIED))
            .with(Protocol::Udp(0))
            .with(Protocol::QuicV1);

        let ipv6_quic = Multiaddr::empty()
            .with(Protocol::Ip6(Ipv6Addr::UNSPECIFIED))
            .with(Protocol::Udp(0))
            .with(Protocol::QuicV1);

        let ipv4_tcp =
            Multiaddr::empty().with(Protocol::Ip4(Ipv4Addr::UNSPECIFIED)).with(Protocol::Tcp(0));

        let ipv6_tcp =
            Multiaddr::empty().with(Protocol::Ip6(Ipv6Addr::UNSPECIFIED)).with(Protocol::Tcp(0));

        let listen_multiaddrs = [ipv4_quic, ipv6_quic, ipv4_tcp, ipv6_tcp];
        let mut any_ok = false;

        for address in listen_multiaddrs {
            debug!(%address, "Starting listening");
            match swarm.listen_on(address.clone()) {
                Ok(_) => {
                    any_ok = true;
                }
                Err(err) => {
                    error!(%address, %err, "Failed to start listener");
                }
            }
        }

        if !any_ok {
            bail!("Failed to start any listener");
        }

        Ok(swarm)
    }
}

#[async_trait]
impl virtual_network_core::mesh::Mesh for Mesh {
    type MeshPeerLink = PeerLink;

    type Identity = Keypair;

    fn generate_identity() -> Self::Identity {
        Keypair::generate_ed25519()
    }

    fn join(
        config: MeshConfig,
        identity: Self::Identity,
    ) -> anyhow::Result<(Self, mpsc::Receiver<MeshEvent<PeerLink>>)> {
        let mut swarm = Self::new_swarm(
            identity,
            &config.secret, /* FIXME: Don't use secret as the network ID directly */
        )?;

        if let Err(err) = swarm.behaviour_mut().dht.bootstrap() {
            warn!(%err, "Failed to start Amino DHT bootstrap");
        }

        info!(peer_id = %swarm.local_peer_id(), "Mesh swarm initialized");

        let shutdown = CancellationToken::new();
        let shutdown_guard = shutdown.clone().drop_guard();
        let (event_tx, event_rx) = mpsc::channel(64);

        // TODO: Refactor
        let task = tokio::spawn(async move {
            let _event_tx = event_tx;
            let mut relay_listeners: HashSet<ListenerId> = HashSet::new();
            let mut tried_relays: HashSet<PeerId> = HashSet::new();

            loop {
                tokio::select! {
                    biased;
                    _ = shutdown.cancelled() => {
                        info!("Shutting down mesh swarm loop");
                        break;
                    }
                    event = swarm.select_next_some() => {
                        match event {
                            SwarmEvent::NewListenAddr { address, .. } => {
                                info!(%address, "Listening on address");
                            }

                            SwarmEvent::ConnectionEstablished { peer_id, endpoint, .. } => {
                                debug!(
                                    %peer_id,
                                    remote_addr = %endpoint.get_remote_address(),
                                    "Connected to libp2p peer",
                                );
                            }

                            SwarmEvent::OutgoingConnectionError { peer_id, error, .. } => {
                                debug!(?peer_id, %error, "Outgoing connection error");
                            }

                            SwarmEvent::ExternalAddrConfirmed { address } => {
                                debug_assert!(
                                    address.iter().any(|p| matches!(p, Protocol::P2pCircuit)),
                                    "Unexpected non-relayed external address confirmed: {address}",
                                );
                                info!(%address, "Confirmed external address");
                            }

                            SwarmEvent::ExternalAddrExpired { address } => {
                                info!(%address, "External address expired");
                            }

                            SwarmEvent::ListenerError { listener_id, error } => {
                                warn!(?listener_id, %error, "Listener error");
                            }

                            SwarmEvent::ListenerClosed { listener_id, addresses, reason } => {
                                if relay_listeners.remove(&listener_id) {
                                    warn!(?listener_id, ?reason, "Relay reservation closed");
                                } else {
                                    warn!(?listener_id, ?addresses, ?reason, "Listener closed");
                                }
                            }

                            // TODO: Refactor when a proper relay implementation is introduced
                            SwarmEvent::Behaviour(MeshBehaviourEvent::Identify(
                                identify::Event::Received { peer_id, info, .. },
                            )) if relay_listeners.len() < TARGET_RELAY_RESERVATIONS
                                && info.protocols.contains(&relay::HOP_PROTOCOL_NAME)
                                && tried_relays.insert(peer_id) =>
                            {
                                if let Some(mut addr) =
                                    info.listen_addrs.into_iter().find(is_public_direct_addr)
                                {
                                    if matches!(addr.iter().last(), Some(Protocol::P2p(_))) {
                                        addr.pop();
                                    }
                                    let circuit_addr = addr
                                        .with(Protocol::P2p(peer_id))
                                        .with(Protocol::P2pCircuit);
                                    debug!(%peer_id, %circuit_addr, "Requesting relay reservation");
                                    match swarm.listen_on(circuit_addr.clone()) {
                                        Ok(id) => {
                                            relay_listeners.insert(id);
                                        }
                                        Err(err) => {
                                            warn!(%peer_id, %circuit_addr, %err, "Failed to listen on relay");
                                        }
                                    }
                                }
                            }

                            SwarmEvent::Behaviour(MeshBehaviourEvent::RelayClient(
                                relay::client::Event::ReservationReqAccepted {
                                    relay_peer_id,
                                    renewal,
                                    ..
                                },
                            )) => {
                                if renewal {
                                    debug!(%relay_peer_id, "Relay reservation renewed");
                                } else {
                                    info!(%relay_peer_id, "Relay reservation accepted");
                                }
                            }

                            _ => {}
                        }
                    }
                }
            }
        });

        Ok((Mesh { _shutdown: shutdown_guard, task }, event_rx))
    }

    async fn leave(self) {
        drop(self._shutdown);
        let _ = self.task.await;
    }
}
