use std::net::Ipv4Addr;
use tracing::info;
use tracing_subscriber::EnvFilter;
use virtual_network_core::mesh::{Mesh, MeshConfig, MeshEvent, PeerLink};
use virtual_network_mesh::Mesh as VirtualMesh;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .init();

    info!("Initializing virtual network mesh...");

    let config = MeshConfig {
        secret: "my-secret-network".to_string(),
        name: "node-1".to_string(),
        virtual_ipv4: Ipv4Addr::new(10, 0, 0, 1),
    };
    let identity = VirtualMesh::generate_identity();

    let (mesh, mut event_rx) = VirtualMesh::join(config, identity)?;

    info!("Mesh initialized! Listening for events. Press Ctrl+C to exit.");

    loop {
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {
                info!("Received Ctrl+C, shutting down mesh...");
                break;
            }
            event = event_rx.recv() => {
                match event {
                    Some(MeshEvent::PeerFound(link)) => {
                        info!(name = %link.name(), ip = %link.virtual_ipv4(), "Peer found");
                    }
                    Some(MeshEvent::PeerLost(link)) => {
                        info!(name = %link.name(), ip = %link.virtual_ipv4(), "Peer lost");
                    }
                    None => {
                        info!("Event channel closed");
                        break;
                    }
                }
            }
        }
    }

    mesh.leave().await;
    Ok(())
}
