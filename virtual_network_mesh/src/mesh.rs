use anyhow::bail;
use async_trait::async_trait;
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
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tokio_util::sync::{CancellationToken, DropGuard};
use tracing::{debug, error, info, warn};
use virtual_network_core::mesh::{MeshConfig, MeshEvent};

use crate::auth::{self, Auth, AuthEvent, PeerInfo};
use crate::tunnel::{PeerLink, Tunnels};

#[derive(NetworkBehaviour)]
struct MeshBehaviour {
    identify: identify::Behaviour,
    ping: ping::Behaviour,
    stream: libp2p_stream::Behaviour,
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
    fn build_network_behaviour(keypair: &Keypair) -> MeshBehaviour {
        let identify_config =
            // TODO: Review `protocol_version` here:
            identify::Config::new("/virtual-network/1.0.0".to_string(), keypair.public())
                // Avoid sharing own addresses to unauthenticated peers
                .with_hide_listen_addrs(true);
        let identify = identify::Behaviour::new(identify_config);
        let ping = ping::Behaviour::new(ping::Config::default());
        let stream = libp2p_stream::Behaviour::new();

        MeshBehaviour { identify, ping, stream }
    }

    fn new_swarm(keypair: Keypair) -> anyhow::Result<Swarm<MeshBehaviour>> {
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
        let mut swarm = Self::new_swarm(identity)?;

        info!(peer_id = %swarm.local_peer_id(), "Mesh swarm initialized");

        let shutdown = CancellationToken::new();
        let shutdown_guard = shutdown.clone().drop_guard();
        let (event_tx, event_rx) = mpsc::channel(64);

        let control = swarm.behaviour().stream.new_control();
        let local_peer_id = *swarm.local_peer_id();
        let local = PeerInfo { name: config.name, virtual_ipv4: config.virtual_ipv4 };
        let mut auth = Auth::new(control.clone(), local_peer_id, local, shutdown.clone())?;
        let mut tunnels = Tunnels::new(control, local_peer_id, event_tx, shutdown.clone())?;

        let task = tokio::spawn(async move {
            loop {
                tokio::select! {
                    biased;
                    _ = shutdown.cancelled() => {
                        info!("Shutting down mesh swarm loop");
                        break;
                    }
                    event = auth.next() => match event {
                        AuthEvent::Authenticated { peer, info } => tunnels.peer_ready(peer, info),
                        AuthEvent::Failed { peer } => {
                            // Closing the connection resets both sides through `ConnectionClosed`,
                            // so they can't keep disagreeing on whether the peer is authenticated.
                            let _ = swarm.disconnect_peer_id(peer);
                        }
                    },
                    Some(peer) = tunnels.handle_next() => {
                        let _ = swarm.disconnect_peer_id(peer);
                    }
                    event = swarm.select_next_some() => {
                        match event {
                            SwarmEvent::NewListenAddr { address, .. } => {
                                info!(%address, "Listening on address");
                            }

                            SwarmEvent::ConnectionEstablished { peer_id, endpoint, .. } => {
                                info!(
                                    %peer_id,
                                    remote_addr = %endpoint.get_remote_address(),
                                    "Connected to peer"
                                );
                            }

                            SwarmEvent::ConnectionClosed { peer_id, num_established: 0, .. } => {
                                auth.peer_disconnected(peer_id);
                                tunnels.peer_disconnected(peer_id);
                            }

                            SwarmEvent::OutgoingConnectionError { peer_id, error, .. } => {
                                warn!(?peer_id, %error, "Outgoing connection error");
                            }

                            SwarmEvent::ExternalAddrConfirmed { address } => {
                                info!(%address, "Confirmed external address");
                            }

                            SwarmEvent::ListenerError { listener_id, error } => {
                                warn!(?listener_id, %error, "Listener error");
                            }

                            SwarmEvent::ListenerClosed { listener_id, addresses, reason } => {
                                warn!(?listener_id, ?addresses, ?reason, "Listener closed");
                            }

                            SwarmEvent::Behaviour(MeshBehaviourEvent::Identify(
                                identify::Event::Received { peer_id, info, .. },
                            )) => {
                                // Only peers running our software are worth authenticating.
                                if info.protocols.contains(&auth::PROTOCOL) {
                                    auth.start(peer_id);
                                }
                            }

                            _ => {}
                        }
                    }
                }
            }

            // Their tasks were cancelled together with the loop, so this only waits for them to
            // close their streams.
            auth.closed().await;
            tunnels.closed().await;
        });

        Ok((Mesh { _shutdown: shutdown_guard, task }, event_rx))
    }

    async fn leave(self) {
        drop(self._shutdown);
        let _ = self.task.await;
    }
}
