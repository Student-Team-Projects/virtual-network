//! Authentication of peers as members of the network.
//!
//! This is a placeholder until the authentication scheme (#7) is implemented: it exchanges each
//! peer's name and virtual IPv4 address over [`PROTOCOL`] and believes whatever the peer claims.
//! What the rest of the mesh relies on is its output, [`Authenticated`], which should only ever be
//! produced for peers that proved their membership.

mod handshake;
mod peer_info;

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use anyhow::ensure;
use libp2p::futures::StreamExt;
use libp2p::{PeerId, StreamProtocol};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;
use tracing::{debug, info, warn};

use handshake::Origin;
use peer_info::MAX_NAME_LEN;
pub(crate) use peer_info::PeerInfo;

pub(crate) const PROTOCOL: StreamProtocol = StreamProtocol::new("/virtual-network/auth/1.0.0");

/// The result of authenticating a peer.
pub(crate) enum AuthEvent {
    /// The peer passed authentication.
    Authenticated { peer: PeerId, info: PeerInfo },
    /// The handshake with the peer failed, so the connection to it can't be trusted. The two
    /// sides may now disagree on whether the peer is authenticated, so the caller should
    /// disconnect it.
    Failed { peer: PeerId },
}

/// How a handshake task ended.
enum Outcome {
    Succeeded(PeerInfo),
    Failed,
    /// The handshake was replaced, the peer disconnected or the mesh is shutting down.
    Cancelled,
}

/// Messages from the handshake tasks spawned by [`Auth`].
struct HandshakeEnded {
    peer: PeerId,
    id: u64,
    outcome: Outcome,
}

/// A handshake in progress.
struct Handshake {
    id: u64,
    cancel: CancellationToken,
}

/// Authenticates connected peers, one handshake at a time per peer.
///
/// Driven by the swarm loop: it reports peers with [`Auth::start`] and [`Auth::peer_disconnected`]
/// and keeps waiting on [`Auth::next`].
///
/// Of two peers, the one with the lower [`PeerId`] starts the handshake and the other one answers.
/// Failed handshakes are reported with [`AuthEvent::Failed`] and not retried.
pub(crate) struct Auth {
    control: libp2p_stream::Control,
    incoming: libp2p_stream::IncomingStreams,
    local_peer_id: PeerId,
    local_info: Arc<PeerInfo>,
    shutdown: CancellationToken,
    tasks: TaskTracker,
    results_tx: mpsc::UnboundedSender<HandshakeEnded>,
    results_rx: mpsc::UnboundedReceiver<HandshakeEnded>,
    in_progress: HashMap<PeerId, Handshake>,
    authenticated: HashSet<PeerId>,
    next_handshake_id: u64,
}

impl Auth {
    /// Starts answering handshakes through `control`. Handshakes stop once `shutdown` is
    /// cancelled.
    pub(crate) fn new(
        mut control: libp2p_stream::Control,
        local_peer_id: PeerId,
        local: PeerInfo,
        shutdown: CancellationToken,
    ) -> anyhow::Result<Self> {
        ensure!(local.name.len() <= MAX_NAME_LEN, "node name is longer than {MAX_NAME_LEN} bytes");
        let incoming = control.accept(PROTOCOL)?;
        let (results_tx, results_rx) = mpsc::unbounded_channel();

        Ok(Self {
            control,
            incoming,
            local_peer_id,
            local_info: Arc::new(local),
            shutdown,
            tasks: TaskTracker::new(),
            results_tx,
            results_rx,
            in_progress: HashMap::new(),
            authenticated: HashSet::new(),
            next_handshake_id: 0,
        })
    }

    /// Starts authenticating the connected `peer`, unless it is authenticated already, a
    /// handshake with it is running, or it's the peer's job to start it.
    pub(crate) fn start(&mut self, peer: PeerId) {
        if self.local_peer_id < peer
            && !self.authenticated.contains(&peer)
            && !self.in_progress.contains_key(&peer)
        {
            debug!(%peer, "Starting authentication");
            self.start_handshake(peer, Origin::Outbound(self.control.clone()));
        }
    }

    /// Forgets `peer` once its last connection closed.
    pub(crate) fn peer_disconnected(&mut self, peer: PeerId) {
        self.authenticated.remove(&peer);
        if let Some(handshake) = self.in_progress.remove(&peer) {
            handshake.cancel.cancel();
        }
    }

    /// Waits until the next handshake succeeds or fails.
    ///
    /// Cancel safe, so it can be used in `tokio::select!`.
    pub(crate) async fn next(&mut self) -> AuthEvent {
        loop {
            // `results_rx` never closes, because `self` holds `results_tx`.
            tokio::select! {
                Some(ended) = self.results_rx.recv() => {
                    if let Some(event) = self.on_handshake_ended(ended) {
                        return event;
                    }
                }
                Some((peer, stream)) = self.incoming.next() => {
                    debug!(%peer, "Answering authentication");
                    self.start_handshake(peer, Origin::Inbound(stream));
                }
            }
        }
    }

    /// Waits until all handshake tasks stopped, after the shutdown token was cancelled.
    pub(crate) async fn closed(&self) {
        self.tasks.close();
        self.tasks.wait().await;
    }

    /// Spawns a task running a handshake with `peer`, replacing the one that might be running.
    fn start_handshake(&mut self, peer: PeerId, origin: Origin) {
        let id = self.next_handshake_id;
        self.next_handshake_id += 1;

        let cancel = self.shutdown.child_token();
        let replaced = self.in_progress.insert(peer, Handshake { id, cancel: cancel.clone() });
        if let Some(replaced) = replaced {
            replaced.cancel.cancel();
        }

        let local = self.local_info.clone();
        let results_tx = self.results_tx.clone();
        self.tasks.spawn(async move {
            let outcome =
                match cancel.run_until_cancelled(handshake::run(peer, origin, &local)).await {
                    Some(Ok(info)) => Outcome::Succeeded(info),
                    Some(Err(err)) => {
                        warn!(%peer, "Authentication failed: {err:#}");
                        Outcome::Failed
                    }
                    None => Outcome::Cancelled,
                };
            let _ = results_tx.send(HandshakeEnded { peer, id, outcome });
        });
    }

    fn on_handshake_ended(&mut self, ended: HandshakeEnded) -> Option<AuthEvent> {
        let HandshakeEnded { peer, id, outcome } = ended;
        if self.in_progress.get(&peer).is_none_or(|handshake| handshake.id != id) {
            // A newer handshake replaced this one, or the peer disconnected.
            return None;
        }
        self.in_progress.remove(&peer);

        match outcome {
            Outcome::Succeeded(info) => {
                info!(%peer, name = %info.name, ip = %info.virtual_ipv4, "Peer authenticated");
                self.authenticated.insert(peer);
                Some(AuthEvent::Authenticated { peer, info })
            }
            Outcome::Failed => Some(AuthEvent::Failed { peer }),
            Outcome::Cancelled => None,
        }
    }
}
