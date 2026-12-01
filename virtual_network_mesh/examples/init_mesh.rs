use std::net::Ipv4Addr;
use virtual_network_core::mesh::{Mesh, MeshConfig, MeshEvent, PeerLink};
use virtual_network_mesh::Mesh as VirtualMesh;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    println!("Initializing virtual network mesh...");

    let config = MeshConfig {
        secret: "my-secret-network".to_string(),
        name: "node-1".to_string(),
        virtual_ipv4: Ipv4Addr::new(10, 0, 0, 1),
    };

    let (mesh, mut event_rx) = VirtualMesh::join(config)?;

    println!("Mesh initialized! Listening for events. Press Ctrl+C to exit.");

    loop {
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {
                println!("\nReceived Ctrl+C, shutting down mesh...");
                break;
            }
            event = event_rx.recv() => {
                match event {
                    Some(MeshEvent::PeerFound(link)) => {
                        println!("Peer found: {} ({})", link.name(), link.virtual_ipv4());
                    }
                    Some(MeshEvent::PeerLost(link)) => {
                        println!("Peer lost: {} ({})", link.name(), link.virtual_ipv4());
                    }
                    None => {
                        println!("Event channel closed.");
                        break;
                    }
                }
            }
        }
    }

    mesh.leave().await;
    Ok(())
}
