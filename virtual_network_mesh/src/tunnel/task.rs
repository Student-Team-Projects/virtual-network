//! The task running a single tunnel.
//!
//! The tunnel's stream carries one frame (see [`crate::framing`]) per IPv4 packet.

use std::io;
use std::sync::Arc;

use libp2p::futures::{AsyncReadExt, AsyncWriteExt};
use libp2p::{PeerId, Stream};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use tracing::{debug, info, warn};
use virtual_network_core::mesh::MeshEvent;

use super::{MAX_PACKET_LEN, PROTOCOL, PeerLink};
use crate::auth::PeerInfo;
use crate::framing::{encode_frame, read_frame};

/// Packets buffered in each direction between a [`PeerLink`] and its stream.
const LINK_QUEUE_CAPACITY: usize = 64;

/// Queued packets are combined into a single write until it reaches this many bytes.
const WRITE_BATCH_LEN: usize = 64 * 1024;

/// Where the stream of a tunnel comes from.
pub(super) enum Origin {
    /// We open the stream to the peer.
    Outbound(libp2p_stream::Control),
    /// The peer opened the stream to us.
    Inbound(Stream),
}

/// A tunnel to a single authenticated peer, run by [`Tunnel::run`].
pub(super) struct Tunnel {
    pub peer: PeerId,
    pub origin: Origin,
    /// What the peer proved about itself during authentication.
    pub info: PeerInfo,
    pub events: mpsc::Sender<MeshEvent<PeerLink>>,
    /// Cancelled when the whole mesh shuts down. No events are sent after that.
    pub shutdown: CancellationToken,
    /// Cancelled when only this tunnel should stop, for example because a newer tunnel to the
    /// same peer replaced it. A child of `shutdown`.
    pub cancel: CancellationToken,
}

impl Tunnel {
    /// Gets the tunnel's stream, announces its [`PeerLink`] with [`MeshEvent::PeerFound`] and
    /// forwards packets until the stream fails or closes, or the tunnel is cancelled. Then
    /// announces [`MeshEvent::PeerLost`] with the same link.
    ///
    /// Returns whether the stream was opened and the link created.
    pub(super) async fn run(self) -> bool {
        let Tunnel { peer, origin, info, events, shutdown, cancel } = self;

        let stream = match origin {
            Origin::Outbound(mut control) => {
                match cancel.run_until_cancelled(control.open_stream(peer, PROTOCOL)).await {
                    Some(Ok(stream)) => stream,
                    Some(Err(err)) => {
                        warn!(%peer, %err, "Failed to open tunnel");
                        return false;
                    }
                    None => return false,
                }
            }
            Origin::Inbound(stream) => stream,
        };

        info!(%peer, name = %info.name, ip = %info.virtual_ipv4, "Tunnel established");

        let (outbound_tx, outbound_rx) = mpsc::channel(LINK_QUEUE_CAPACITY);
        let (inbound_tx, inbound_rx) = mpsc::channel(LINK_QUEUE_CAPACITY);
        let link = Arc::new(PeerLink::new(info.name, info.virtual_ipv4, outbound_tx, inbound_rx));

        if !emit(&events, &shutdown, MeshEvent::PeerFound(link.clone())).await {
            return true;
        }

        match cancel.run_until_cancelled(forward(stream, outbound_rx, inbound_tx)).await {
            Some(Ok(())) => info!(%peer, "Tunnel closed by peer"),
            Some(Err(err)) => info!(%peer, %err, "Tunnel failed"),
            None => debug!(%peer, "Tunnel cancelled"),
        }

        // The channels to the link were dropped with `forward`, so its `send_packet` and
        // `recv_packet` now fail.
        emit(&events, &shutdown, MeshEvent::PeerLost(link)).await;
        true
    }
}

/// Sends `event` unless the mesh is shutting down. Returns whether it was sent.
async fn emit(
    events: &mpsc::Sender<MeshEvent<PeerLink>>,
    shutdown: &CancellationToken,
    event: MeshEvent<PeerLink>,
) -> bool {
    tokio::select! {
        biased;
        _ = shutdown.cancelled() => false,
        sent = events.send(event) => sent.is_ok(),
    }
}

/// Writes packets from `outbound_rx` to the stream and packets read from the stream to
/// `inbound_tx`, until either direction stops.
///
/// Returns `Ok` when the peer closed the stream.
async fn forward(
    stream: Stream,
    mut outbound_rx: mpsc::Receiver<Vec<u8>>,
    inbound_tx: mpsc::Sender<Vec<u8>>,
) -> io::Result<()> {
    let (mut reader, mut writer) = stream.split();

    let send = async move {
        let mut batch = Vec::new();
        while let Some(packet) = outbound_rx.recv().await {
            batch.clear();
            encode_frame(&mut batch, &packet);
            while batch.len() < WRITE_BATCH_LEN
                && let Ok(packet) = outbound_rx.try_recv()
            {
                encode_frame(&mut batch, &packet);
            }

            writer.write_all(&batch).await?;
            writer.flush().await?;
        }
        writer.close().await
    };

    let receive = async move {
        while let Some(packet) = read_frame(&mut reader, MAX_PACKET_LEN).await? {
            if inbound_tx.send(packet).await.is_err() {
                break;
            }
        }
        Ok(())
    };

    tokio::select! {
        result = send => result,
        result = receive => result,
    }
}
