//! Tunnels carrying raw IPv4 packets between authenticated peers, one libp2p stream per pair of
//! peers.
//!
//! [`Tunnels`] decides when tunnels are opened and accepted, `task` runs each tunnel.

mod link;
mod task;

use std::collections::HashMap;
use std::time::Duration;

use libp2p::futures::StreamExt;
use libp2p::{PeerId, Stream, StreamProtocol};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;
use tracing::{debug, warn};
use virtual_network_core::RECV_BUFFER_SIZE;
use virtual_network_core::mesh::MeshEvent;

use crate::auth::PeerInfo;
pub use link::PeerLink;
use task::{Origin, Tunnel};

pub(crate) const PROTOCOL: StreamProtocol = StreamProtocol::new("/virtual-network/tunnel/1.0.0");

/// The largest packet a tunnel carries: anything bigger would not fit in a receive buffer.
pub(crate) const MAX_PACKET_LEN: usize = RECV_BUFFER_SIZE;
const _: () = assert!(MAX_PACKET_LEN <= u16::MAX as usize, "packets must fit the length prefix");

/// Delay before reopening a tunnel to a peer that is still connected, doubled after every
/// consecutive failed attempt up to [`MAX_RETRY_DELAY`].
const RETRY_DELAY: Duration = Duration::from_secs(1);
const MAX_RETRY_DELAY: Duration = Duration::from_secs(60);

/// How long a tunnel stream from a peer that isn't ready yet is kept, waiting for
/// [`Tunnels::peer_ready`].
///
/// The peer opens the tunnel as soon as its side of the authentication finishes, which can be
/// just before ours does.
const EARLY_STREAM_TIMEOUT: Duration = Duration::from_secs(10);

/// Messages from the tasks spawned by [`Tunnels`].
enum Internal {
    /// A tunnel task stopped.
    TunnelEnded { peer: PeerId, id: u64, established: bool },
    /// The retry delay for opening a tunnel to `peer` passed.
    RetryTunnel { peer: PeerId },
    /// An early stream from `peer` waited too long for the peer to become ready.
    EarlyStreamExpired { peer: PeerId, id: u64 },
}

/// A peer that tunnels can be opened to.
struct ReadyPeer {
    info: PeerInfo,
    /// Consecutive failed attempts to open a tunnel to the peer.
    failures: u32,
}

/// The tunnel task currently responsible for a peer.
struct ActiveTunnel {
    id: u64,
    cancel: CancellationToken,
}

/// A tunnel stream that arrived before its peer was ready.
struct EarlyStream {
    id: u64,
    stream: Stream,
}

/// Keeps one tunnel open to every authenticated peer.
///
/// Driven by the swarm loop: it reports peers with [`Tunnels::peer_ready`] and
/// [`Tunnels::peer_disconnected`], and keeps calling [`Tunnels::handle_next`].
///
/// Of two peers, the one with the lower [`PeerId`] opens the tunnel and the other one accepts it,
/// so they don't open two tunnels to each other at the same time.
///
/// Each tunnel runs in its own task and announces its [`PeerLink`] with [`MeshEvent`]s itself, so
/// a slow event consumer never holds up the swarm.
pub(crate) struct Tunnels {
    control: libp2p_stream::Control,
    incoming: libp2p_stream::IncomingStreams,
    local_peer_id: PeerId,
    events: mpsc::Sender<MeshEvent<PeerLink>>,
    shutdown: CancellationToken,
    /// Tunnel tasks and timers.
    tasks: TaskTracker,
    internal_tx: mpsc::UnboundedSender<Internal>,
    internal_rx: mpsc::UnboundedReceiver<Internal>,
    ready: HashMap<PeerId, ReadyPeer>,
    tunnels: HashMap<PeerId, ActiveTunnel>,
    early: HashMap<PeerId, EarlyStream>,
    next_id: u64,
}

impl Tunnels {
    /// Starts accepting tunnels through `control`. Tunnels announce their links on `events` and
    /// stop once `shutdown` is cancelled.
    pub(crate) fn new(
        mut control: libp2p_stream::Control,
        local_peer_id: PeerId,
        events: mpsc::Sender<MeshEvent<PeerLink>>,
        shutdown: CancellationToken,
    ) -> anyhow::Result<Self> {
        let incoming = control.accept(PROTOCOL)?;
        let (internal_tx, internal_rx) = mpsc::unbounded_channel();

        Ok(Self {
            control,
            incoming,
            local_peer_id,
            events,
            shutdown,
            tasks: TaskTracker::new(),
            internal_tx,
            internal_rx,
            ready: HashMap::new(),
            tunnels: HashMap::new(),
            early: HashMap::new(),
            next_id: 0,
        })
    }

    /// Marks the authenticated `peer` as ready for a tunnel, and opens one if that's our job.
    pub(crate) fn peer_ready(&mut self, peer: PeerId, info: PeerInfo) {
        match self.ready.get_mut(&peer) {
            Some(ready) => ready.info = info,
            None => {
                self.ready.insert(peer, ReadyPeer { info, failures: 0 });
            }
        }

        match self.early.remove(&peer) {
            Some(early) => self.start_tunnel(peer, Origin::Inbound(early.stream)),
            None => self.open_tunnel(peer),
        }
    }

    /// Forgets `peer` once its last connection closed. Its tunnel stops by itself, since its
    /// stream was on a closed connection.
    pub(crate) fn peer_disconnected(&mut self, peer: PeerId) {
        self.ready.remove(&peer);
        self.early.remove(&peer);
    }

    /// Waits for and handles the next incoming tunnel or message from a tunnel task.
    ///
    /// Returns a peer that should be disconnected: one that opened a tunnel but never became
    /// ready, so the two sides disagree on whether it is authenticated.
    ///
    /// Cancel safe, so it can be used in `tokio::select!`.
    pub(crate) async fn handle_next(&mut self) -> Option<PeerId> {
        // `internal_rx` never closes, because `self` holds `internal_tx`.
        tokio::select! {
            Some(message) = self.internal_rx.recv() => self.on_internal(message),
            Some((peer, stream)) = self.incoming.next() => {
                self.accept(peer, stream);
                None
            }
        }
    }

    /// Waits until all tunnel tasks stopped, after the shutdown token was cancelled.
    ///
    /// Takes `&mut self` to keep the swarm loop `Send`, since the early streams aren't `Sync`.
    pub(crate) async fn closed(&mut self) {
        self.early.clear();
        self.tasks.close();
        self.tasks.wait().await;
    }

    fn next_id(&mut self) -> u64 {
        let id = self.next_id;
        self.next_id += 1;
        id
    }

    /// Accepts a tunnel from `peer`, or keeps the stream for a while if the peer isn't ready yet.
    fn accept(&mut self, peer: PeerId, stream: Stream) {
        if self.ready.contains_key(&peer) {
            debug!(%peer, "Accepting tunnel");
            self.start_tunnel(peer, Origin::Inbound(stream));
            return;
        }

        debug!(%peer, "Holding tunnel from a peer that isn't ready yet");
        let id = self.next_id();
        self.early.insert(peer, EarlyStream { id, stream });

        let internal_tx = self.internal_tx.clone();
        let shutdown = self.shutdown.clone();
        self.tasks.spawn(async move {
            let timeout = tokio::time::sleep(EARLY_STREAM_TIMEOUT);
            if shutdown.run_until_cancelled(timeout).await.is_some() {
                let _ = internal_tx.send(Internal::EarlyStreamExpired { peer, id });
            }
        });
    }

    /// Whether we, and not `peer`, are responsible for opening the tunnel between us.
    fn opens_tunnel_to(&self, peer: PeerId) -> bool {
        self.local_peer_id < peer
    }

    /// Opens a tunnel to `peer` if it's ready, has none yet and it's our job to open it.
    fn open_tunnel(&mut self, peer: PeerId) {
        if self.opens_tunnel_to(peer)
            && self.ready.contains_key(&peer)
            && !self.tunnels.contains_key(&peer)
        {
            debug!(%peer, "Opening tunnel");
            self.start_tunnel(peer, Origin::Outbound(self.control.clone()));
        }
    }

    /// Spawns a task running a tunnel to the ready `peer`, replacing the one it might already
    /// have.
    fn start_tunnel(&mut self, peer: PeerId, origin: Origin) {
        let Some(ready) = self.ready.get(&peer) else {
            return;
        };
        let info = ready.info.clone();

        let id = self.next_id();
        let cancel = self.shutdown.child_token();
        let replaced = self.tunnels.insert(peer, ActiveTunnel { id, cancel: cancel.clone() });
        if let Some(replaced) = replaced {
            debug!(%peer, "Replacing existing tunnel");
            replaced.cancel.cancel();
        }

        let tunnel = Tunnel {
            peer,
            origin,
            info,
            events: self.events.clone(),
            shutdown: self.shutdown.clone(),
            cancel,
        };
        let internal_tx = self.internal_tx.clone();
        self.tasks.spawn(async move {
            let established = tunnel.run().await;
            let _ = internal_tx.send(Internal::TunnelEnded { peer, id, established });
        });
    }

    /// Handles a message from a task. Returns a peer that should be disconnected.
    fn on_internal(&mut self, message: Internal) -> Option<PeerId> {
        match message {
            Internal::TunnelEnded { peer, id, established } => {
                if self.tunnels.get(&peer).is_none_or(|tunnel| tunnel.id != id) {
                    // A newer tunnel replaced this one.
                    return None;
                }
                self.tunnels.remove(&peer);

                let ready = self.ready.get_mut(&peer)?;
                ready.failures = if established { 0 } else { ready.failures.saturating_add(1) };
                let failures = ready.failures;

                if self.opens_tunnel_to(peer) {
                    let delay = RETRY_DELAY
                        .saturating_mul(2u32.saturating_pow(failures))
                        .min(MAX_RETRY_DELAY);
                    self.schedule_retry(peer, delay);
                }
                None
            }

            Internal::RetryTunnel { peer } => {
                self.open_tunnel(peer);
                None
            }

            Internal::EarlyStreamExpired { peer, id } => {
                if self.early.get(&peer).is_none_or(|early| early.id != id) {
                    return None;
                }
                warn!(%peer, "Peer opened a tunnel but never became ready");
                self.early.remove(&peer);
                Some(peer)
            }
        }
    }

    fn schedule_retry(&self, peer: PeerId, delay: Duration) {
        debug!(%peer, ?delay, "Retrying tunnel later");
        let internal_tx = self.internal_tx.clone();
        let shutdown = self.shutdown.clone();
        self.tasks.spawn(async move {
            if shutdown.run_until_cancelled(tokio::time::sleep(delay)).await.is_some() {
                let _ = internal_tx.send(Internal::RetryTunnel { peer });
            }
        });
    }
}
