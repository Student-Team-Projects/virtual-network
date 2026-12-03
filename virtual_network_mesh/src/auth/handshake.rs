//! A single authentication handshake.
//!
//! Each side sends one frame (see [`crate::framing`]) with its encoded [`PeerInfo`].

use std::time::Duration;

use anyhow::Context;
use libp2p::futures::AsyncWriteExt;
use libp2p::{PeerId, Stream};

use super::{PROTOCOL, PeerInfo};
use crate::framing::{encode_frame, read_frame};

/// How long a handshake may take.
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);

/// Where the stream of a handshake comes from.
pub(super) enum Origin {
    /// We open the stream to the peer.
    Outbound(libp2p_stream::Control),
    /// The peer opened the stream to us.
    Inbound(Stream),
}

/// Runs a handshake with `peer`, returning the info it claims about itself.
pub(super) async fn run(
    peer: PeerId,
    origin: Origin,
    local: &PeerInfo,
) -> anyhow::Result<PeerInfo> {
    let mut stream = match origin {
        Origin::Outbound(mut control) => {
            control.open_stream(peer, PROTOCOL).await.context("failed to open stream")?
        }
        Origin::Inbound(stream) => stream,
    };

    tokio::time::timeout(HANDSHAKE_TIMEOUT, exchange(&mut stream, local))
        .await
        .context("handshake timed out")?
}

/// Sends our info and reads the peer's.
async fn exchange(stream: &mut Stream, local: &PeerInfo) -> anyhow::Result<PeerInfo> {
    // TODO(#7): prove that both peers are members of the network, and tie the exchanged info to
    // that proof, instead of believing whatever the peer sends.
    let mut frame = Vec::new();
    encode_frame(&mut frame, &local.encode());
    stream.write_all(&frame).await?;
    stream.flush().await?;

    let reply = read_frame(stream, PeerInfo::MAX_ENCODED_LEN)
        .await?
        .context("peer closed the stream during the handshake")?;
    let remote = PeerInfo::decode(&reply)?;

    stream.close().await?;
    Ok(remote)
}
