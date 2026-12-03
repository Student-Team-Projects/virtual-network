use std::net::Ipv4Addr;
use std::sync::Arc;

use rand::Rng;
use tracing::info;
use virtual_network_core::mesh::{Mesh as _, MeshConfig, MeshEvent, PeerLink as _};
use virtual_network_core::network::VirtualNetwork;
use virtual_network_core::router::Router as _;
use virtual_network_driver::tun::TunDriver;
use virtual_network_mesh::Mesh;
use virtual_network_router::Router;

/// Runs the virtual network until Ctrl+C.
pub async fn run() -> anyhow::Result<()> {
    // TODO: load the configuration from a file instead of hardcoding it.
    let network = VirtualNetwork::new(Ipv4Addr::new(100, 64, 0, 0), 24)?;
    let virtual_ipv4 = random_host(network);
    let config = MeshConfig {
        secret: "demo-secret".to_string(),
        name: format!("node-{virtual_ipv4}"),
        virtual_ipv4,
    };
    info!(name = %config.name, %virtual_ipv4, %network, "starting daemon");

    // TODO: load the interface name from the configuration instead of hardcoding it.
    let interface_name = "vn0";

    let driver = TunDriver::new(interface_name, virtual_ipv4, &network)?;
    let router = Router::new(Arc::new(driver), network);

    // TODO: load the identity from a file instead of generating a new one on every start.
    let (mesh, mut events) = Mesh::join(config, Mesh::generate_identity())?;

    loop {
        tokio::select! {
            _ = tokio::signal::ctrl_c() => break,
            event = events.recv() => match event {
                Some(MeshEvent::PeerFound(peer)) => {
                    info!(name = %peer.name(), ip = %peer.virtual_ipv4(), "peer found");
                    router.add_peer_link(peer);
                }
                Some(MeshEvent::PeerLost(peer)) => {
                    info!(name = %peer.name(), ip = %peer.virtual_ipv4(), "peer lost");
                    router.remove_peer_link(peer);
                }
                None => break,
            },
        }
    }

    info!("shutting down");
    mesh.leave().await;
    Ok(())
}

/// Picks a random host address in `network`.
///
/// Temporary until the virtual IP comes from the configuration.
fn random_host(network: VirtualNetwork) -> Ipv4Addr {
    let first = u32::from(network.network()) + 1;
    let last = u32::from(network.broadcast()) - 1;
    Ipv4Addr::from(rand::thread_rng().gen_range(first..=last))
}
