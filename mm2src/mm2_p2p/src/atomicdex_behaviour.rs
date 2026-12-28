use crate::{adex_ping::AdexPing,
            peers_exchange::{strip_p2p_suffix, PeerAddresses, PeersExchange},
            redial_guard::{LocalClose, RedialGuardConfig, RedialGuards, UnreachableHoldoff},
            request_response::{build_request_response_behaviour, LocalFailure, PeerRequest, PeerResponse,
                               RequestResponseBehaviour, RequestResponseBehaviourEvent, RequestResponseSender},
            runtime::{SwarmRuntimeOps, SWARM_RUNTIME},
            NetworkInfo, NetworkPorts, RelayAddress, RelayAddressError};
use derive_more::Display;
use futures::{channel::{mpsc::{channel, Receiver, Sender},
                        oneshot},
              future::{abortable, join_all, poll_fn, AbortHandle},
              Future, SinkExt, StreamExt};
use libp2p::core::transport::{timeout::TransportTimeoutError, Boxed as BoxedTransport};
use libp2p::floodsub::{Floodsub, FloodsubEvent, Topic as FloodsubTopic};
use libp2p::gossipsub::{Behaviour as Gossipsub, ConfigBuilder as GossipsubConfigBuilder, Event as GossipsubEvent,
                        IdentTopic as Topic, Message as GossipsubMessage, MessageAuthenticity, MessageId, TopicHash,
                        ValidationMode};
use libp2p::{core::{ConnectedPoint, Multiaddr, Transport},
             identity,
             multiaddr::Protocol,
             noise,
             request_response::ResponseChannel,
             swarm::{dial_opts::DialOpts, ConnectionError, DialError, ListenError, NetworkBehaviour, Swarm,
                     SwarmEvent},
             PeerId};
use log::{debug, error, info, warn, Level};
use rand::seq::SliceRandom;
use rand::Rng;
use std::{collections::hash_map::{DefaultHasher, HashMap},
          hash::{Hash, Hasher},
          net::IpAddr,
          task::{Context, Poll},
          time::Duration};
use wasm_timer::{Instant, Interval};

use crate::decode_message;
#[cfg(feature = "application")] use crate::encode_message;
#[cfg(feature = "application")]
use common::msgpack_bounds::check_msgpack_bounds;
#[cfg(feature = "application")] use futures::FutureExt;
#[cfg(feature = "application")]
use serde::{Deserialize, Serialize};
#[cfg(feature = "application")]
use std::time::{SystemTime, UNIX_EPOCH};

pub type AdexCmdTx = Sender<AdexBehaviourCmd>;
pub type AdexEventRx = Receiver<AdexBehaviourEvent>;

/// The hook used to spawn background futures on the swarm runtime.
type AdexSpawnFn = fn(Box<dyn Future<Output = ()> + Send + Unpin + 'static>) -> ();

#[cfg(all(test, not(target_arch = "wasm32")))] mod tests;

/// Content-addressed gossipsub message id (R13): the payload bytes followed by the sequence number are
/// fed through `Hash` into the standard library's default hasher, and the 64-bit result is encoded as
/// exactly 8 bytes, big-endian. The id is a wire value (IHAVE/IWANT), so the preimage and encoding
/// must not change.
fn gossipsub_message_id(data: &[u8], sequence_number: Option<u64>) -> MessageId {
    let mut s = DefaultHasher::new();
    // `Vec<u8>` and `[u8]` hash identically (length prefix, then bytes).
    data.hash(&mut s);
    sequence_number.hash(&mut s);
    MessageId::from(s.finish().to_be_bytes().to_vec())
}

pub const PEERS_TOPIC: &str = "PEERS";
pub(crate) const CONNECTED_RELAYS_CHECK_INTERVAL: Duration = Duration::from_secs(30);
const ANNOUNCE_INTERVAL: Duration = Duration::from_secs(600);
const ANNOUNCE_INITIAL_DELAY: Duration = Duration::from_secs(60);
const CHANNEL_BUF_SIZE: usize = 1024 * 8;
#[cfg(feature = "application")]
const MAX_ALLOWED_CLOCK_SKEW_SECS: u64 = 20;

#[cfg(feature = "application")]
enum PeerClockCheck {
    Passed,
    Failed,
    Inconclusive,
}

#[cfg(feature = "application")]
#[derive(Deserialize, Serialize)]
enum NetworkInfoRequest {
    GetMm2Version,
    CurrentTimestamp,
}

#[cfg(feature = "application")]
#[derive(Deserialize, Serialize)]
enum WireP2PRequest {
    Ordermatch,
    NetworkInfo(NetworkInfoRequest),
}

/// Returns info about connected peers
pub async fn get_peers_info(mut cmd_tx: AdexCmdTx) -> HashMap<String, Vec<String>> {
    let (result_tx, rx) = oneshot::channel();
    let cmd = AdexBehaviourCmd::GetPeersInfo { result_tx };
    cmd_tx.send(cmd).await.expect("Rx should be present");
    rx.await.expect("Tx should be present")
}

/// Returns current gossipsub mesh state
pub async fn get_gossip_mesh(mut cmd_tx: AdexCmdTx) -> HashMap<String, Vec<String>> {
    let (result_tx, rx) = oneshot::channel();
    let cmd = AdexBehaviourCmd::GetGossipMesh { result_tx };
    cmd_tx.send(cmd).await.expect("Rx should be present");
    rx.await.expect("Tx should be present")
}

pub async fn get_gossip_peer_topics(mut cmd_tx: AdexCmdTx) -> HashMap<String, Vec<String>> {
    let (result_tx, rx) = oneshot::channel();
    let cmd = AdexBehaviourCmd::GetGossipPeerTopics { result_tx };
    cmd_tx.send(cmd).await.expect("Rx should be present");
    rx.await.expect("Tx should be present")
}

pub async fn get_gossip_topic_peers(mut cmd_tx: AdexCmdTx) -> HashMap<String, Vec<String>> {
    let (result_tx, rx) = oneshot::channel();
    let cmd = AdexBehaviourCmd::GetGossipTopicPeers { result_tx };
    cmd_tx.send(cmd).await.expect("Rx should be present");
    rx.await.expect("Tx should be present")
}

pub async fn get_relay_mesh(mut cmd_tx: AdexCmdTx) -> Vec<String> {
    let (result_tx, rx) = oneshot::channel();
    let cmd = AdexBehaviourCmd::GetRelayMesh { result_tx };
    cmd_tx.send(cmd).await.expect("Rx should be present");
    rx.await.expect("Tx should be present")
}

/// The relays this node is connected to, as peer ID strings. An empty list when the command cannot be sent
/// or the reply channel is dropped: no relay is known then, which is never an error for the caller.
pub async fn get_connected_relays(mut cmd_tx: AdexCmdTx) -> Vec<String> {
    let (result_tx, rx) = oneshot::channel();
    let cmd = AdexBehaviourCmd::GetConnectedRelays { result_tx };
    if cmd_tx.send(cmd).await.is_err() {
        return Vec::new();
    }
    rx.await.unwrap_or_default()
}

#[derive(Debug)]
pub struct AdexResponseChannel(ResponseChannel<PeerResponse>);

impl From<ResponseChannel<PeerResponse>> for AdexResponseChannel {
    fn from(res: ResponseChannel<PeerResponse>) -> Self { AdexResponseChannel(res) }
}

impl From<AdexResponseChannel> for ResponseChannel<PeerResponse> {
    fn from(res: AdexResponseChannel) -> Self { res.0 }
}

#[derive(Debug)]
pub enum AdexBehaviourCmd {
    Subscribe {
        /// Subscribe to this topic
        topic: String,
    },
    /// Leave a topic this node subscribed to. A relay stays subscribed to every topic, so the command has no
    /// effect there.
    Unsubscribe {
        /// Unsubscribe from this topic
        topic: String,
    },
    PublishMsg {
        topics: Vec<String>,
        msg: Vec<u8>,
        /// Queue the message in the priority lane of every connection it is written to
        /// (CRD ch.28 §28.9B RQ1 item 9).
        priority: bool,
    },
    PublishMsgFrom {
        topics: Vec<String>,
        msg: Vec<u8>,
        from: PeerId,
        /// Queue the message in the priority lane of every connection it is written to
        /// (CRD ch.28 §28.9B RQ1 item 9).
        priority: bool,
    },
    /// Request relays sequential until a response is received.
    RequestAnyRelay {
        req: Vec<u8>,
        response_tx: oneshot::Sender<Option<(PeerId, Vec<u8>)>>,
    },
    /// Request given peers and collect all their responses.
    RequestPeers {
        req: Vec<u8>,
        peers: Vec<String>,
        response_tx: oneshot::Sender<Vec<(PeerId, AdexResponse)>>,
    },
    /// Request relays and collect all their responses.
    RequestRelays {
        req: Vec<u8>,
        response_tx: oneshot::Sender<Vec<(PeerId, AdexResponse)>>,
    },
    /// Send a response using a `response_channel`.
    SendResponse {
        /// Response to a request.
        res: AdexResponse,
        /// Pass the same `response_channel` as that was obtained from [`AdexBehaviourEvent::PeerRequest`].
        response_channel: AdexResponseChannel,
    },
    GetPeersInfo {
        result_tx: oneshot::Sender<HashMap<String, Vec<String>>>,
    },
    GetGossipMesh {
        result_tx: oneshot::Sender<HashMap<String, Vec<String>>>,
    },
    GetGossipPeerTopics {
        result_tx: oneshot::Sender<HashMap<String, Vec<String>>>,
    },
    GetGossipTopicPeers {
        result_tx: oneshot::Sender<HashMap<String, Vec<String>>>,
    },
    GetRelayMesh {
        result_tx: oneshot::Sender<Vec<String>>,
    },
    /// The relays this node is connected to (not only those in the mesh).
    GetConnectedRelays {
        result_tx: oneshot::Sender<Vec<String>>,
    },
    /// Add a reserved peer to the peer exchange.
    AddReservedPeer {
        peer: PeerId,
        addresses: PeerAddresses,
    },
    PropagateMessage {
        message_id: MessageId,
        propagation_source: PeerId,
        /// Queue the propagated message in the priority lane of every connection it is written
        /// to (CRD ch.28 §28.9B RQ1 item 9).
        priority: bool,
    },
    /// Mark a cached message as validated without forwarding it (CRD ch.32 R-F3b, D11).
    ValidateMessage {
        message_id: MessageId,
    },
}

/// The structure is the same as `PeerResponse`,
/// but is used to prevent `PeerResponse` from being used outside the network implementation.
#[derive(Debug, Eq, PartialEq)]
pub enum AdexResponse {
    Ok {
        response: Vec<u8>,
    },
    None,
    Err {
        error: String,
    },
    /// A failure of this node's own request (see [`LocalFailure`]); it is never sent to a peer.
    LocalErr {
        kind: LocalFailure,
        error: String,
    },
}

impl From<PeerResponse> for AdexResponse {
    fn from(res: PeerResponse) -> Self {
        match res {
            PeerResponse::Ok { res } => AdexResponse::Ok { response: res },
            PeerResponse::None => AdexResponse::None,
            PeerResponse::Err { err } => AdexResponse::Err { error: err },
            PeerResponse::LocalErr { kind, err } => AdexResponse::LocalErr { kind, error: err },
        }
    }
}

impl From<AdexResponse> for PeerResponse {
    fn from(res: AdexResponse) -> Self {
        match res {
            AdexResponse::Ok { response } => PeerResponse::Ok { res: response },
            AdexResponse::None => PeerResponse::None,
            // Only an answer to a peer's request is converted this way, and a local failure is never one.
            AdexResponse::Err { error } | AdexResponse::LocalErr { error, .. } => PeerResponse::Err { err: error },
        }
    }
}

/// The structure consists of GossipsubEvent and RequestResponse events.
/// It is used to prevent the network events from being used outside the network implementation.
#[derive(Debug)]
pub enum AdexBehaviourEvent {
    /// A message has been received.
    /// Derived from GossipsubEvent.
    Message(PeerId, MessageId, GossipsubMessage),
    /// A remote subscribed to a topic.
    Subscribed {
        /// Remote that has subscribed.
        peer_id: PeerId,
        /// The topic it has subscribed to.
        topic: TopicHash,
    },
    /// A remote unsubscribed from a topic.
    Unsubscribed {
        /// Remote that has unsubscribed.
        peer_id: PeerId,
        /// The topic it has subscribed from.
        topic: TopicHash,
    },
    /// A remote peer sent a request and waits for a response.
    PeerRequest {
        /// Remote that sent this request.
        peer_id: PeerId,
        /// The serialized data.
        request: Vec<u8>,
        /// A channel for sending a response to this request.
        /// The channel is used to identify the peer on the network that is waiting for an answer to this request.
        /// See [`AdexBehaviourCmd::SendResponse`].
        response_channel: AdexResponseChannel,
    },
    /// A connected relay joined this node's relay mesh (CRD ch.32 §32.9B R-MP4). The application
    /// uses it to publish the keep-alive round that follows a reconnect.
    RelayMeshJoined {
        /// The relay that joined the mesh.
        peer_id: PeerId,
    },
    /// The last connection to a relay closed (CRD ch.32 §32.9B R-MP2 item 2, the close signal).
    RelayConnectionClosed {
        /// The relay.
        peer_id: PeerId,
    },
}

/// Aggregate counters of the gossip send queues, for metrics (CRD ch.32 §32.9B R-MP5).
pub use libp2p::gossipsub::SendQueueSnapshot;

/// AtomicDEX libp2p Network behaviour implementation.
///
/// This composed behaviour contains exactly the five sub-behaviours bound by the substrate
/// contract (R6). Application state (the event-forwarding channel, the command receiver, the
/// spawn hook and the pending clock-check map) lives in the swarm driver loop in
/// [`start_gossipsub`] rather than in the behaviour, because the fork's 0.52-era
/// `#[derive(NetworkBehaviour)]` no longer supports ignored non-behaviour fields.
#[derive(NetworkBehaviour)]
pub struct AtomicDexBehaviour {
    gossipsub: Gossipsub,
    floodsub: Floodsub,
    request_response: RequestResponseBehaviour,
    peers_exchange: PeersExchange,
    ping: AdexPing,
}

/// Converts a gossipsub event into the application-facing [`AdexBehaviourEvent`], or `None` for
/// events that carry no application meaning.
fn gossipsub_event_to_adex(event: GossipsubEvent) -> Option<AdexBehaviourEvent> {
    match event {
        GossipsubEvent::Message {
            propagation_source,
            message_id,
            message,
        } => Some(AdexBehaviourEvent::Message(propagation_source, message_id, message)),
        GossipsubEvent::Subscribed { peer_id, topic } => Some(AdexBehaviourEvent::Subscribed { peer_id, topic }),
        GossipsubEvent::Unsubscribed { peer_id, topic } => Some(AdexBehaviourEvent::Unsubscribed { peer_id, topic }),
        GossipsubEvent::GossipsubNotSupported { .. } => None,
        // The pressure level feeds the queue signal inside the behaviour, and the application reads that
        // (`relay_queue_signal`), so it always sees the current level and not a stream of changes it could miss.
        GossipsubEvent::SendQueuePressure {
            peer_id,
            connection_id,
            raised,
        } => {
            debug!(
                "Gossip send queue pressure toward peer {} on connection {:?}: {}",
                peer_id,
                connection_id,
                if raised { "raised" } else { "cleared" }
            );
            None
        },
        GossipsubEvent::RelayMeshJoined { peer_id } => Some(AdexBehaviourEvent::RelayMeshJoined { peer_id }),
        // The queue signal is read from the behaviour (`relay_queue_signal`), so the application always sees the
        // current level.
        GossipsubEvent::SendQueueSignal { .. } => None,
        GossipsubEvent::RelayConnectionClosed { peer_id } => {
            Some(AdexBehaviourEvent::RelayConnectionClosed { peer_id })
        },
    }
}

impl AtomicDexBehaviour {
    #[cfg(feature = "application")]
    fn is_current_timestamp_request(request: &[u8]) -> bool {
        // A value outside the bounds is dropped, and counted, where the request is decoded for handling.
        if check_msgpack_bounds(request).is_err() {
            return false;
        }
        matches!(
            decode_message::<WireP2PRequest>(request),
            Ok(WireP2PRequest::NetworkInfo(NetworkInfoRequest::CurrentTimestamp))
        ) || matches!(
            decode_message::<NetworkInfoRequest>(request),
            Ok(NetworkInfoRequest::CurrentTimestamp)
        )
    }

    #[cfg(feature = "application")]
    fn request_peer_clock_check(
        swarm: &mut AtomicDexSwarm,
        pending_clock_checks: &mut HashMap<PeerId, oneshot::Receiver<PeerResponse>>,
        peer_id: PeerId,
    ) {
        let request = match encode_message(&WireP2PRequest::NetworkInfo(NetworkInfoRequest::CurrentTimestamp)) {
            Ok(req) => req,
            Err(e) => {
                error!("Error serializing clock-check request for peer {}: {}", peer_id, e);
                return;
            },
        };

        let (response_tx, response_rx) = oneshot::channel();
        let request = PeerRequest { req: request };
        swarm
            .behaviour_mut()
            .request_response
            .send_request(&peer_id, request, response_tx);
        pending_clock_checks.insert(peer_id, response_rx);
    }

    #[cfg(feature = "application")]
    fn current_utc_timestamp_secs() -> u64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("SystemTime must be greater than unix epoch")
            .as_secs()
    }

    #[cfg(feature = "application")]
    fn peer_clock_check_result(response: PeerResponse) -> PeerClockCheck {
        let peer_timestamp = match response {
            PeerResponse::Ok { res } => match decode_message::<u64>(&res) {
                Ok(timestamp) => timestamp,
                Err(e) => {
                    error!("Malformed peer timestamp response: {}", e);
                    return PeerClockCheck::Failed;
                },
            },
            PeerResponse::None => return PeerClockCheck::Inconclusive,
            PeerResponse::Err { err } | PeerResponse::LocalErr { err, .. } => {
                debug!("Peer clock check inconclusive: {}", err);
                return PeerClockCheck::Inconclusive;
            },
        };

        let now = Self::current_utc_timestamp_secs();
        let diff = now.abs_diff(peer_timestamp);
        if diff > MAX_ALLOWED_CLOCK_SKEW_SECS {
            error!(
                "Peer clock skew {}s exceeds allowed {}s",
                diff, MAX_ALLOWED_CLOCK_SKEW_SECS
            );
            return PeerClockCheck::Failed;
        }

        PeerClockCheck::Passed
    }

    #[cfg(feature = "application")]
    fn process_pending_clock_checks(
        swarm: &mut AtomicDexSwarm,
        pending_clock_checks: &mut HashMap<PeerId, oneshot::Receiver<PeerResponse>>,
        guards: &mut RedialGuards,
        cx: &mut Context,
    ) {
        let pending_checks = std::mem::take(pending_clock_checks);
        let mut still_pending = HashMap::new();

        for (peer_id, mut response_rx) in pending_checks {
            match response_rx.poll_unpin(cx) {
                Poll::Ready(Ok(response)) => match Self::peer_clock_check_result(response) {
                    PeerClockCheck::Passed => (),
                    PeerClockCheck::Failed => {
                        if Swarm::disconnect_peer_id(swarm, peer_id).is_err() {
                            error!("Peer {} disconnect error after failed clock check", peer_id);
                        } else {
                            // The admission close allows no early redial (CRD ch.28 R27a item 1a).
                            guards.early.mark_local_close(peer_id, LocalClose::Other);
                        }
                    },
                    PeerClockCheck::Inconclusive => {
                        debug!("Keeping peer {} after inconclusive clock check", peer_id);
                    },
                },
                Poll::Ready(Err(_)) => {
                    debug!("Keeping peer {} after missing clock-check response", peer_id);
                },
                Poll::Pending => {
                    still_pending.insert(peer_id, response_rx);
                },
            }
        }

        *pending_clock_checks = still_pending;
    }

    fn notify_on_adex_event(event_tx: &mut Sender<AdexBehaviourEvent>, event: AdexBehaviourEvent) {
        if let Err(e) = event_tx.try_send(event) {
            error!("notify_on_adex_event error {}", e);
        }
    }

    fn process_cmd(swarm: &mut AtomicDexSwarm, spawn_fn: AdexSpawnFn, cmd: AdexBehaviourCmd) {
        match cmd {
            AdexBehaviourCmd::Subscribe { topic } => {
                let topic = Topic::new(topic);
                if let Err(e) = swarm.behaviour_mut().gossipsub.subscribe(&topic) {
                    error!("Error subscribing to topic {}: {:?}", topic, e);
                }
            },
            AdexBehaviourCmd::Unsubscribe { topic } => {
                let topic = Topic::new(topic);
                if let Err(e) = swarm.behaviour_mut().gossipsub.unsubscribe(&topic) {
                    error!("Error unsubscribing from topic {}: {:?}", topic, e);
                }
            },
            AdexBehaviourCmd::PublishMsg { topics, msg, priority } => {
                for topic in topics {
                    if let Err(e) =
                        swarm
                            .behaviour_mut()
                            .gossipsub
                            .publish_with_priority(Topic::new(topic), msg.clone(), priority)
                    {
                        error!("Error publishing message: {:?}", e);
                    }
                }
            },
            AdexBehaviourCmd::PublishMsgFrom {
                topics,
                msg,
                from,
                priority,
            } => {
                for topic in topics {
                    if let Err(e) = swarm.behaviour_mut().gossipsub.publish_from_with_priority(
                        Topic::new(topic),
                        msg.clone(),
                        from,
                        priority,
                    ) {
                        error!("Error publishing message from {}: {:?}", from, e);
                    }
                }
            },
            AdexBehaviourCmd::RequestAnyRelay { req, response_tx } => {
                let relays = swarm.behaviour().gossipsub.get_relay_mesh();
                // spawn the `request_any_peer` future
                let future = request_any_peer(relays, req, swarm.behaviour().request_response.sender(), response_tx);
                spawn_fn(Box::new(Box::pin(future)));
            },
            AdexBehaviourCmd::RequestPeers {
                req,
                peers,
                response_tx,
            } => {
                let peers = peers
                    .into_iter()
                    .filter_map(|peer| match peer.parse() {
                        Ok(p) => Some(p),
                        Err(e) => {
                            error!("Error on parse peer id {:?}: {:?}", peer, e);
                            None
                        },
                    })
                    .collect();
                let future = request_peers(peers, req, swarm.behaviour().request_response.sender(), response_tx);
                spawn_fn(Box::new(Box::pin(future)));
            },
            AdexBehaviourCmd::RequestRelays { req, response_tx } => {
                let relays = swarm.behaviour().gossipsub.get_relay_mesh();
                // spawn the `request_peers` future
                let future = request_peers(relays, req, swarm.behaviour().request_response.sender(), response_tx);
                spawn_fn(Box::new(Box::pin(future)));
            },
            AdexBehaviourCmd::SendResponse { res, response_channel } => {
                if let Err(response) = swarm
                    .behaviour_mut()
                    .request_response
                    .send_response(response_channel.into(), res.into())
                {
                    error!("Error sending response: {:?}", response);
                }
            },
            AdexBehaviourCmd::GetPeersInfo { result_tx } => {
                let result = swarm
                    .behaviour()
                    .gossipsub
                    .get_peers_connections()
                    .into_iter()
                    .map(|(peer_id, connected_points)| {
                        let peer_id = peer_id.to_base58();
                        let connected_points = connected_points
                            .into_iter()
                            .map(|(_conn_id, point)| match point {
                                ConnectedPoint::Dialer { address, .. } => address.to_string(),
                                ConnectedPoint::Listener { send_back_addr, .. } => send_back_addr.to_string(),
                            })
                            .collect();
                        (peer_id, connected_points)
                    })
                    .collect();
                if result_tx.send(result).is_err() {
                    debug!("Result rx is dropped");
                }
            },
            AdexBehaviourCmd::GetGossipMesh { result_tx } => {
                let result = swarm
                    .behaviour()
                    .gossipsub
                    .get_mesh()
                    .iter()
                    .map(|(topic, peers)| {
                        let topic = topic.to_string();
                        let peers = peers.iter().map(|peer| peer.to_string()).collect();
                        (topic, peers)
                    })
                    .collect();
                if result_tx.send(result).is_err() {
                    debug!("Result rx is dropped");
                }
            },
            AdexBehaviourCmd::GetGossipPeerTopics { result_tx } => {
                let result = swarm
                    .behaviour()
                    .gossipsub
                    .get_all_peer_topics()
                    .iter()
                    .map(|(peer, topics)| {
                        let peer = peer.to_string();
                        let topics = topics.iter().map(|topic| topic.to_string()).collect();
                        (peer, topics)
                    })
                    .collect();
                if result_tx.send(result).is_err() {
                    error!("Result rx is dropped");
                }
            },
            AdexBehaviourCmd::GetGossipTopicPeers { result_tx } => {
                let result = swarm
                    .behaviour()
                    .gossipsub
                    .get_all_topic_peers()
                    .iter()
                    .map(|(topic, peers)| {
                        let topic = topic.to_string();
                        let peers = peers.iter().map(|peer| peer.to_string()).collect();
                        (topic, peers)
                    })
                    .collect();
                if result_tx.send(result).is_err() {
                    error!("Result rx is dropped");
                }
            },
            AdexBehaviourCmd::GetRelayMesh { result_tx } => {
                let result = swarm
                    .behaviour()
                    .gossipsub
                    .get_relay_mesh()
                    .into_iter()
                    .map(|peer| peer.to_string())
                    .collect();
                if result_tx.send(result).is_err() {
                    error!("Result rx is dropped");
                }
            },
            AdexBehaviourCmd::GetConnectedRelays { result_tx } => {
                let result = swarm
                    .behaviour()
                    .gossipsub
                    .connected_relays()
                    .into_iter()
                    .map(|peer| peer.to_string())
                    .collect();
                if result_tx.send(result).is_err() {
                    error!("Result rx is dropped");
                }
            },
            AdexBehaviourCmd::AddReservedPeer { peer, addresses } => {
                swarm
                    .behaviour_mut()
                    .peers_exchange
                    .add_peer_addresses_to_reserved_peers(&peer, addresses);
            },
            AdexBehaviourCmd::PropagateMessage {
                message_id,
                propagation_source,
                priority,
            } => {
                if let Err(e) = swarm.behaviour_mut().gossipsub.propagate_message_with_priority(
                    &message_id,
                    &propagation_source,
                    priority,
                ) {
                    error!("Error propagating message {}: {:?}", message_id, e);
                }
            },
            AdexBehaviourCmd::ValidateMessage { message_id } => {
                swarm
                    .behaviour_mut()
                    .gossipsub
                    .validate_message_without_forwarding(&message_id);
            },
        }
    }

    fn announce_listeners(&mut self, listeners: PeerAddresses) {
        let serialized = rmp_serde::to_vec(&listeners).expect("PeerAddresses serialization should never fail");
        self.floodsub.publish(FloodsubTopic::new(PEERS_TOPIC), serialized);
    }

    pub fn connected_relays_len(&self) -> usize { self.gossipsub.connected_relays_len() }

    pub fn relay_mesh_len(&self) -> usize { self.gossipsub.relay_mesh_len() }

    pub fn received_messages_in_period(&self) -> (Duration, usize) { self.gossipsub.get_received_messages_in_period() }

    pub fn connected_peers_len(&self) -> usize { self.gossipsub.get_num_peers() }

    /// The send queue counters of all connections (CRD ch.32 §32.9B R-MP5).
    pub fn send_queue_snapshot(&self) -> SendQueueSnapshot { self.gossipsub.send_queue_snapshot() }

    /// Whether the queue signal of CRD ch.32 §32.9B R-MP2 item 2 is raised toward any connection to a relay: the
    /// data queue has held something for 2 seconds, or the pressure level of CRD ch.28 §28.9B RQ1 item 8 is raised.
    pub fn relay_queue_signal(&self) -> bool { self.gossipsub.relay_queue_signal() }

    /// How many times the queue signal was raised toward a relay connection since start.
    pub fn queue_signals_raised(&self) -> u64 { self.gossipsub.queue_signals_raised() }
}

/// Dispatches an event produced by the composed [`AtomicDexBehaviour`] to the application layer.
///
/// This replaces the pre-0.52 `NetworkBehaviourEventProcess` impls: the derive macro no longer
/// drives event handling, so the swarm loop invokes this function for every
/// `SwarmEvent::Behaviour`.
fn handle_behaviour_event(
    swarm: &mut AtomicDexSwarm,
    event_tx: &mut Sender<AdexBehaviourEvent>,
    event: AtomicDexBehaviourEvent,
) {
    match event {
        AtomicDexBehaviourEvent::Gossipsub(event) => {
            if let Some(adex_event) = gossipsub_event_to_adex(event) {
                AtomicDexBehaviour::notify_on_adex_event(event_tx, adex_event);
            }
        },
        AtomicDexBehaviourEvent::Floodsub(FloodsubEvent::Message(message)) => {
            for topic in &message.topics {
                if topic == &FloodsubTopic::new(PEERS_TOPIC) {
                    let addresses: PeerAddresses = match decode_message(&message.data) {
                        Ok(a) => a,
                        Err(e) => {
                            debug!("peers topic: dropped a value from {} ({})", message.source, e);
                            return;
                        },
                    };
                    swarm
                        .behaviour_mut()
                        .peers_exchange
                        .add_peer_addresses_to_known_peers(&message.source, addresses);
                }
            }
        },
        AtomicDexBehaviourEvent::Floodsub(_) => {},
        AtomicDexBehaviourEvent::RequestResponse(RequestResponseBehaviourEvent::InboundRequest {
            peer_id,
            request,
            response_channel,
        }) => {
            #[cfg(feature = "application")]
            if AtomicDexBehaviour::is_current_timestamp_request(&request.req) {
                let response = match encode_message(&AtomicDexBehaviour::current_utc_timestamp_secs()) {
                    Ok(now) => PeerResponse::Ok { res: now },
                    Err(e) => PeerResponse::Err {
                        err: format!("Error serializing current timestamp: {}", e),
                    },
                };

                if let Err(response) = swarm
                    .behaviour_mut()
                    .request_response
                    .send_response(response_channel, response)
                {
                    error!("Error sending timestamp response: {:?}", response);
                }
                return;
            }

            let event = AdexBehaviourEvent::PeerRequest {
                peer_id,
                request: request.req,
                response_channel: response_channel.into(),
            };
            // forward the event to the AdexBehaviourCmd handler
            AtomicDexBehaviour::notify_on_adex_event(event_tx, event);
        },
        AtomicDexBehaviourEvent::PeersExchange(_) => {},
        AtomicDexBehaviourEvent::Ping(_) => {},
    }
}

/// Custom types mapping the complex associated types of AtomicDexBehaviour to the ExpandedSwarm
type AtomicDexSwarm = Swarm<AtomicDexBehaviour>;

/// How many known peers maintenance considers when it looks for dialable ones. The peers exchange keeps at most about
/// a hundred known peers, so this takes all of them.
const MAX_PEER_CANDIDATES: usize = 1024;

/// One tick of the relay-connection maintenance (CRD ch.28 RQ1a item 4). The candidates are chosen among the
/// addresses that the redial guards of R27a allow: an address dialed less than the guard interval ago (item 1) and a
/// bootstrap address whose peer is connected (item 2) are filtered out before the candidates are chosen, so that
/// they do not use up a dial slot.
fn maintain_connection_to_relays(
    swarm: &mut AtomicDexSwarm,
    bootstrap_addresses: &[Multiaddr],
    guards: &mut RedialGuards,
    now: Instant,
) {
    let behaviour = swarm.behaviour();
    let connected_relays = behaviour.gossipsub.connected_relays();
    let mesh_n_low = behaviour.gossipsub.get_config().mesh_n_low();
    let mesh_n = behaviour.gossipsub.get_config().mesh_n();
    // allow 2 * mesh_n_high connections to other nodes
    let max_n = behaviour.gossipsub.get_config().mesh_n_high() * 2;

    let local_peer_id = *Swarm::local_peer_id(swarm);

    let mut rng = rand::thread_rng();
    if connected_relays.len() < mesh_n_low {
        let to_connect_num = mesh_n - connected_relays.len();
        // The node never dials itself (CRD ch.28 R8c item 5): peers exchange does not hold its own entry, and the
        // candidate filter excludes it as well.
        let known_peers = swarm
            .behaviour_mut()
            .peers_exchange
            .get_random_peers(MAX_PEER_CANDIDATES, |peer| {
                *peer != local_peer_id && !connected_relays.contains(peer)
            });
        // A peer with no dialable address is not a candidate (R27a item 1).
        let dialable_peers: Vec<(PeerId, Vec<Multiaddr>)> = known_peers
            .into_iter()
            .filter_map(|(peer, addresses)| {
                let holdoff = swarm.behaviour().peers_exchange.holdoff();
                let dialable = guards.dialable_peer_addresses(
                    addresses,
                    now,
                    |addr| swarm.behaviour().gossipsub.is_connected_to_addr(addr),
                    |addr| holdoff.is_held_off(addr, now),
                );
                (!dialable.is_empty()).then_some((peer, dialable))
            })
            .collect();
        let to_connect: Vec<(PeerId, Vec<Multiaddr>)> = dialable_peers
            .choose_multiple(&mut rng, to_connect_num)
            .cloned()
            .collect();

        // choose some random bootstrap addresses to connect if peers exchange returned not enough peers
        if to_connect.len() < to_connect_num {
            let connect_bootstrap_num = to_connect_num - to_connect.len();
            let available_bootstrap = guards.dialable_bootstrap(
                bootstrap_addresses,
                now,
                |addr| swarm.behaviour().gossipsub.is_connected_to_addr(addr),
                |peer| swarm.is_connected(peer),
            );

            if to_connect.is_empty() && available_bootstrap.is_empty() {
                // CRD ch.28 R27a item 3: at most once per guard interval while the number of relays is unchanged.
                let level = guards.short_of_relays.level(connected_relays.len(), now);
                log::log!(
                    level,
                    "P2P relays below low watermark: connected {}, need {}; no known peers or seednodes available to dial",
                    connected_relays.len(),
                    mesh_n_low
                );
            } else if available_bootstrap.is_empty() {
                debug!(
                    "P2P relays below low watermark: connected {}, need {}; peer exchange returned {}, no seednodes available",
                    connected_relays.len(),
                    mesh_n_low,
                    to_connect.len()
                );
            }

            let selected_bootstrap: Vec<Multiaddr> = available_bootstrap
                .choose_multiple(&mut rng, connect_bootstrap_num)
                .map(|addr| (*addr).clone())
                .collect();
            for addr in selected_bootstrap {
                dial_bootstrap_addr(swarm, guards, addr, "relay maintenance", now);
            }
        }
        for (peer, addresses) in to_connect {
            for addr in addresses {
                // A bootstrap dial of this tick may have dialed the address already.
                if swarm.behaviour().gossipsub.is_connected_to_addr(&addr) || guards.is_guarded(&addr, now) {
                    continue;
                }
                dial_peer_addr(swarm, guards, peer, addr, "peer exchange relay maintenance", now);
            }
        }
    }

    if connected_relays.len() > max_n {
        let to_disconnect_num = connected_relays.len() - max_n;
        let relays_mesh = swarm.behaviour().gossipsub.get_relay_mesh();
        let not_in_mesh: Vec<_> = connected_relays
            .iter()
            .filter(|peer| !relays_mesh.contains(peer))
            .collect();
        for peer in not_in_mesh.choose_multiple(&mut rng, to_disconnect_num) {
            if !swarm.behaviour().peers_exchange.is_reserved_peer(peer) {
                info!("Disconnecting peer {}", peer);
                if Swarm::disconnect_peer_id(swarm, **peer).is_err() {
                    error!("Peer {} disconnect error", peer);
                } else {
                    // The relay-count close allows no early redial (CRD ch.28 R27a item 1a).
                    guards.early.mark_local_close(**peer, LocalClose::Other);
                }
            }
        }
    }

    for relay in connected_relays {
        if !swarm.behaviour().peers_exchange.is_known_peer(&relay) {
            swarm.behaviour_mut().peers_exchange.add_known_peer(relay);
        }
    }
}

fn announce_my_addresses(swarm: &mut AtomicDexSwarm) {
    let global_listeners: PeerAddresses = Swarm::listeners(swarm)
        .filter(|listener| {
            for protocol in listener.iter() {
                if let Protocol::Ip4(ip) = protocol {
                    return crate::ip_helpers::ipv4_is_global(&ip);
                }
            }
            false
        })
        .take(1)
        .cloned()
        .collect();
    if !global_listeners.is_empty() {
        swarm.behaviour_mut().announce_listeners(global_listeners);
    }
}

#[derive(Debug, Display)]
pub enum AdexBehaviourError {
    #[display(fmt = "{}", _0)]
    ParsingRelayAddress(RelayAddressError),
    #[display(fmt = "Error listening on '{}': {}", address, error)]
    ListenOn { address: String, error: String },
    #[display(fmt = "Invalid WSS key or certificate configuration: {}", _0)]
    WssConfig(String),
    #[display(fmt = "Failed to set up the encrypted P2P transport: {}", _0)]
    NoiseConfig(String),
}

impl From<RelayAddressError> for AdexBehaviourError {
    fn from(e: RelayAddressError) -> Self { AdexBehaviourError::ParsingRelayAddress(e) }
}

fn listen_on_addr(swarm: &mut AtomicDexSwarm, addr: Multiaddr) -> Result<(), AdexBehaviourError> {
    match Swarm::listen_on(swarm, addr.clone()) {
        Ok(listener_id) => {
            info!("P2P listener {:?} scheduled on {}", listener_id, addr);
            Ok(())
        },
        Err(e) => {
            error!("Failed to start P2P listener on {}: {}", addr, e);
            Err(AdexBehaviourError::ListenOn {
                address: addr.to_string(),
                error: e.to_string(),
            })
        },
    }
}

/// Dials a configured bootstrap address. The dial is recorded for the dial guard (CRD ch.28 R27a item 1) whether or
/// not it succeeds, and its connection ID is remembered so that the peer it reaches is recorded as the peer of the
/// address (item 2) and the address is known when the connection closes (item 1a).
fn dial_bootstrap_addr(
    swarm: &mut AtomicDexSwarm,
    guards: &mut RedialGuards,
    addr: Multiaddr,
    reason: &str,
    now: Instant,
) {
    guards.record_dial(&addr, now);
    let opts = DialOpts::unknown_peer_id().address(addr.clone()).build();
    let connection_id = opts.connection_id();
    guards.seeds.dial_started(addr.clone(), connection_id);
    guards.early.dial_started(addr.clone(), connection_id);
    match Swarm::dial(swarm, opts) {
        Ok(_) => info!("Dialed {} ({})", addr, reason),
        Err(e) => {
            guards.seeds.dial_not_scheduled(&addr, connection_id);
            guards.early.dial_ended(connection_id);
            error!("P2P bootstrap dial scheduling failed for {} ({}): {}", addr, reason, e)
        },
    }
}

/// Dials an address of a known peer. The dial is recorded for the dial guard (CRD ch.28 R27a item 1), and its
/// connection ID is remembered so that the address is known when the connection closes (item 1a).
fn dial_peer_addr(
    swarm: &mut AtomicDexSwarm,
    guards: &mut RedialGuards,
    peer: PeerId,
    addr: Multiaddr,
    reason: &str,
    now: Instant,
) {
    guards.record_dial(&addr, now);
    // The same options as `Swarm::dial` builds from an address; they carry the identifier of the connection.
    let opts = DialOpts::unknown_peer_id().address(addr.clone()).build();
    let connection_id = opts.connection_id();
    guards.early.dial_started(addr.clone(), connection_id);
    match Swarm::dial(swarm, opts) {
        Ok(_) => info!("Dialed peer {} at {} ({})", peer, addr, reason),
        Err(e) => {
            guards.early.dial_ended(connection_id);
            error!(
                "P2P peer dial scheduling failed for peer {} at {} ({}): {}",
                peer, addr, reason, e
            )
        },
    }
}

/// How often an address or a source is reported at the high log level (INFO or WARN) when its connections keep
/// failing; the reports in between are logged at DEBUG.
const CONNECTION_FAILURE_LOG_INTERVAL: Duration = Duration::from_secs(3600);
/// How many addresses or sources are remembered. The map of the incoming sources is cleared when it is full; that of
/// the outgoing addresses evicts its key with the oldest failure. Either way its memory stays bounded.
const MAX_CONNECTION_FAILURE_LOG_KEYS: usize = 256;

/// The time of the last high-level report per key.
struct ConnectionFailureLog<K> {
    last_high: HashMap<K, Instant>,
}

impl<K> Default for ConnectionFailureLog<K> {
    fn default() -> Self {
        ConnectionFailureLog {
            last_high: HashMap::new(),
        }
    }
}

impl<K: Hash + Eq> ConnectionFailureLog<K> {
    /// The level an event naming `keys` is logged at at `now`: `high` when any key was not reported at the high
    /// level within [`CONNECTION_FAILURE_LOG_INTERVAL`] (the keys that were not are marked as reported), DEBUG
    /// otherwise.
    fn level(&mut self, keys: impl IntoIterator<Item = K>, now: Instant, high: Level) -> Level {
        let mut level = Level::Debug;
        for key in keys {
            let reported_recently = self
                .last_high
                .get(&key)
                .is_some_and(|last| now.duration_since(*last) < CONNECTION_FAILURE_LOG_INTERVAL);
            if reported_recently {
                continue;
            }
            if self.last_high.len() >= MAX_CONNECTION_FAILURE_LOG_KEYS && !self.last_high.contains_key(&key) {
                self.last_high.clear();
            }
            self.last_high.insert(key, now);
            level = high;
        }
        level
    }
}

/// The cause of a failed dial of one address, in the terms of the log line (CRD ch.28 R27).
#[derive(Debug, Eq, PartialEq)]
enum DialFailureCause {
    /// The TCP connection was refused.
    Refused,
    /// The dial ended on the 20 s bound of the transport upgrade.
    NoAnswer,
    /// A timed-out I/O operation of the operating system.
    TimedOut,
    /// Any other failure: the text of the transport library.
    Other(String),
}

impl std::fmt::Display for DialFailureCause {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            DialFailureCause::Refused => f.write_str("connection refused"),
            DialFailureCause::NoAnswer => write!(f, "no answer within {} s", TRANSPORT_UPGRADE_TIMEOUT.as_secs()),
            DialFailureCause::TimedOut => f.write_str("timed out"),
            DialFailureCause::Other(text) => f.write_str(text),
        }
    }
}

/// The bound on connection setup and protocol upgrade of an outgoing dial.
const TRANSPORT_UPGRADE_TIMEOUT: Duration = Duration::from_secs(20);

/// The inner error of the transport library's timeout layer with its type erased, so that the upgrade timeout can be
/// recognized by its concrete type (`TransportTimeoutError<ErasedTransportError>`) in the chain of a dial error. It
/// prints and chains as the error it holds.
#[derive(Debug)]
struct ErasedTransportError(Box<dyn std::error::Error + Send + Sync>);

impl std::fmt::Display for ErasedTransportError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result { self.0.fmt(f) }
}

impl std::error::Error for ErasedTransportError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> { Some(self.0.as_ref()) }
}

fn erase_timeout_error<E>(error: TransportTimeoutError<E>) -> TransportTimeoutError<ErasedTransportError>
where
    E: std::error::Error + Send + Sync + 'static,
{
    match error {
        TransportTimeoutError::Timeout => TransportTimeoutError::Timeout,
        TransportTimeoutError::TimerError(e) => TransportTimeoutError::TimerError(e),
        TransportTimeoutError::Other(e) => TransportTimeoutError::Other(ErasedTransportError(Box::new(e))),
    }
}

/// The cause of the failed dial that `error` is. Walks the error and its sources: an `io::Error` is looked at for its
/// kind and then followed into the error it wraps (`io::Error::source` skips that one).
fn dial_failure_cause(error: &(dyn std::error::Error + 'static)) -> DialFailureCause {
    let mut current: Option<&(dyn std::error::Error + 'static)> = Some(error);
    while let Some(error) = current {
        if let Some(timeout) = error.downcast_ref::<TransportTimeoutError<ErasedTransportError>>() {
            if matches!(timeout, TransportTimeoutError::Timeout) {
                return DialFailureCause::NoAnswer;
            }
        }
        if let Some(io_error) = error.downcast_ref::<std::io::Error>() {
            match io_error.kind() {
                std::io::ErrorKind::ConnectionRefused => return DialFailureCause::Refused,
                std::io::ErrorKind::TimedOut => return DialFailureCause::TimedOut,
                _ => {},
            }
            current = match io_error.get_ref() {
                Some(inner) => Some(inner as &(dyn std::error::Error + 'static)),
                None => None,
            };
            continue;
        }
        current = error.source();
    }
    DialFailureCause::Other(error.to_string())
}

/// The addresses of a failed outgoing dial that count toward the hold-off of CRD ch.28 R27d item 1: those of a
/// transport error whose cause is "connection refused", "no answer within 20 s" or "timed out", except the ones that
/// `is_exempt` names (item 5). Other causes and other dial errors count nothing.
fn counting_failure_addresses(error: &DialError, mut is_exempt: impl FnMut(&Multiaddr) -> bool) -> Vec<Multiaddr> {
    let DialError::Transport(failures) = error else {
        return Vec::new();
    };
    failures
        .iter()
        .filter(|(address, failure)| {
            matches!(
                dial_failure_cause(failure),
                DialFailureCause::Refused | DialFailureCause::NoAnswer | DialFailureCause::TimedOut
            ) && !is_exempt(address)
        })
        .map(|(address, _)| address.clone())
        .collect()
}

/// Records the counting failures of one dial in the hold-off record and logs each hold-off that starts (R27d items 2
/// and 7).
fn record_counting_failures(holdoff: &mut UnreachableHoldoff, addresses: &[Multiaddr], now: Instant) {
    for address in addresses {
        if let Some(length) = holdoff.record_failure(address, now) {
            debug!(
                "P2P address {} is not dialed for {} min: its dials keep failing",
                strip_p2p_suffix(address),
                length.as_secs() / 60
            );
        }
    }
}

/// The address that an established connection was dialed through: the connection clears the hold-off of that address
/// (R27d item 3). An inbound connection names none.
fn dialed_address(endpoint: &ConnectedPoint) -> Option<&Multiaddr> {
    match endpoint {
        ConnectedPoint::Dialer { address, .. } => Some(address),
        ConnectedPoint::Listener { .. } => None,
    }
}

/// The text of an outgoing dial failure for the log: for a transport error each failed address, named without a
/// trailing `/p2p/<peer id>`, with its cause, joined by "; "; the error's own text otherwise.
fn outgoing_failure_text(error: &DialError) -> String {
    match error {
        DialError::Transport(failures) if !failures.is_empty() => failures
            .iter()
            .map(|(address, failure)| format!("{}: {}", strip_p2p_suffix(address), dial_failure_cause(failure)))
            .collect::<Vec<_>>()
            .join("; "),
        other => other.to_string(),
    }
}

/// The log line of an outgoing dial failure; the count of failures since the last warning, when there is one,
/// ends the line once.
fn outgoing_failure_line(peer_id: Option<PeerId>, failure: &str, suppressed: Option<u32>) -> String {
    let mut line = format!("P2P outgoing connection failed for peer {:?}: {}", peer_id, failure);
    if let Some(n) = suppressed {
        line.push_str(&format!(" (failures since the last warning: {})", n));
    }
    line
}

/// What an outgoing connection failure is keyed by.
#[derive(Clone, Debug, Eq, Hash, PartialEq)]
enum DialFailureKey {
    /// An address the error names, without its trailing `/p2p/<peer id>` component.
    Address(Multiaddr),
    /// The peer the dial was for, when the error names no address.
    Peer(PeerId),
    /// The error names neither an address nor a peer.
    Unknown,
}

/// The keys of an outgoing connection failure: every address the error names, or the peer ID when it names none.
fn dial_failure_keys(peer_id: Option<PeerId>, error: &DialError) -> Vec<DialFailureKey> {
    let mut keys: Vec<DialFailureKey> = match error {
        DialError::Transport(failures) => failures
            .iter()
            .map(|(address, _)| DialFailureKey::Address(strip_p2p_suffix(address)))
            .collect(),
        DialError::WrongPeerId { endpoint, .. } | DialError::LocalPeerId { endpoint } => {
            vec![DialFailureKey::Address(strip_p2p_suffix(endpoint.get_remote_address()))]
        },
        _ => Vec::new(),
    };
    if keys.is_empty() {
        keys.push(peer_id.map_or(DialFailureKey::Unknown, DialFailureKey::Peer));
    }
    keys
}

/// The gaps since the last WARN of an outgoing failure key after which its next failure is logged at WARN again: the
/// first gap follows the first WARN, the second the second WARN, and so on. With the first WARN at 0, the WARN lines
/// of a key that fails without a pause fall at 0, 1 h, 6 h and 24 h; the last gap repeats, so every later one follows
/// 24 h after the previous.
const OUTGOING_FAILURE_WARN_GAPS: [Duration; 3] = [
    Duration::from_secs(3600),
    Duration::from_secs(5 * 3600),
    Duration::from_secs(18 * 3600),
];
/// The gap after the WARN lines of [`OUTGOING_FAILURE_WARN_GAPS`] are used up.
const OUTGOING_FAILURE_WARN_GAP_REPEATED: Duration = Duration::from_secs(24 * 3600);

/// What is remembered of one key of an outgoing connection failure.
struct DialFailureState {
    /// The time of the last WARN of this key.
    last_warn: Instant,
    /// The time of the last failure of this key, the eviction order.
    last_failure: Instant,
    /// How many WARN lines this key has had.
    warns: usize,
    /// How many failures of this key were logged at DEBUG since its last WARN.
    suppressed: u32,
    /// The peer ID the last failure of this key was recorded for, to forget the key when that peer connects.
    peer_id: Option<PeerId>,
}

impl DialFailureState {
    /// The time that has to pass after the last WARN before the next one.
    fn warn_gap(&self) -> Duration {
        OUTGOING_FAILURE_WARN_GAPS
            .get(self.warns - 1)
            .copied()
            .unwrap_or(OUTGOING_FAILURE_WARN_GAP_REPEATED)
    }
}

/// The back-off of the WARN lines of outgoing connection failures, per key.
#[derive(Default)]
struct DialFailureBackoff {
    states: HashMap<DialFailureKey, DialFailureState>,
}

impl DialFailureBackoff {
    /// The level an outgoing failure naming `keys` is logged at at `now`: WARN when any key is due (a new key, or one
    /// whose gap since its last WARN has passed), DEBUG otherwise. Only the due keys advance a step. The second value
    /// is the largest count of DEBUG-level failures since the last WARN among the due keys that had a WARN before;
    /// it is `None` when no due key had.
    fn level(&mut self, peer_id: Option<PeerId>, keys: Vec<DialFailureKey>, now: Instant) -> (Level, Option<u32>) {
        let mut level = Level::Debug;
        let mut suppressed: Option<u32> = None;
        for key in keys {
            match self.states.get_mut(&key) {
                Some(state) => {
                    state.last_failure = now;
                    if peer_id.is_some() {
                        state.peer_id = peer_id;
                    }
                    if now.duration_since(state.last_warn) >= state.warn_gap() {
                        suppressed = Some(suppressed.map_or(state.suppressed, |n| n.max(state.suppressed)));
                        state.suppressed = 0;
                        state.warns += 1;
                        state.last_warn = now;
                        level = Level::Warn;
                    } else {
                        state.suppressed = state.suppressed.saturating_add(1);
                    }
                },
                None => {
                    if self.states.len() >= MAX_CONNECTION_FAILURE_LOG_KEYS {
                        let oldest = self
                            .states
                            .iter()
                            .min_by_key(|(_, state)| state.last_failure)
                            .map(|(key, _)| key.clone());
                        if let Some(oldest) = oldest {
                            self.states.remove(&oldest);
                        }
                    }
                    self.states.insert(key, DialFailureState {
                        last_warn: now,
                        last_failure: now,
                        warns: 1,
                        suppressed: 0,
                        peer_id,
                    });
                    level = Level::Warn;
                },
            }
        }
        (level, suppressed)
    }

    /// Forgets the keys of a peer a connection was established with, so that its next failure is a first failure:
    /// its `Peer` key, the `Address` key of the dialed address (`None` for an incoming connection) and every key
    /// recorded for its peer ID.
    fn forget_peer(&mut self, peer_id: PeerId, dialed: Option<&Multiaddr>) {
        self.states.remove(&DialFailureKey::Peer(peer_id));
        if let Some(address) = dialed {
            self.states.remove(&DialFailureKey::Address(strip_p2p_suffix(address)));
        }
        self.states.retain(|_, state| state.peer_id != Some(peer_id));
    }
}

/// How a closed connection is logged.
enum ConnectionClosedLog<'a, E> {
    /// Closed without a cause: INFO, "closed cleanly".
    Clean,
    /// A surplus connection that idled out while the peer stays connected: INFO, "idle connection ... closed".
    IdleDuplicate,
    /// The last connection to a connected relay that was not in the relay mesh idled out: INFO, "idle connection
    /// ... closed" (CRD ch.28 R27b).
    IdleRelayOutsideMesh,
    /// Closed with a cause that is a failure, or the last connection to a relay-mesh member or to a peer that is not
    /// a relay idled out: WARN. Carries the cause.
    Error(&'a ConnectionError<E>),
}

/// Classifies a `SwarmEvent::ConnectionClosed` by the type of its cause and the connections left to the peer
/// (CRD ch.32 R-F3b and D11, maintainer decision BF).
///
/// The swarm offers each gossipsub message for a peer to that peer's connections in a fixed order of its own, not the
/// order they were established. A later connection receives a message only when an earlier one's command queue is
/// full.
///
/// Only the first connection established to a mesh peer is held open regardless of traffic. Any other connection that
/// carries nothing for gossipsub's idle timeout closes with [`ConnectionError::KeepAliveTimeout`], while the peer
/// stays connected through the remaining one. Under load that happens mainly when the overflow that kept a
/// connection busy goes away, which R-F3b as amended (D11) makes common. On a quiet mesh it happens whenever
/// neither end sends on that connection.
///
/// That is not an error, so a keep-alive timeout with `remaining > 0` is [`ConnectionClosedLog::IdleDuplicate`].
///
/// The last connection to a connected relay that was not in this node's relay mesh when it closed
/// (`relay_outside_mesh`, CRD ch.28 R27b) idles out as the normal end of a connection nothing uses, so a keep-alive
/// timeout of it is [`ConnectionClosedLog::IdleRelayOutsideMesh`]. The caller takes the input from the gossipsub
/// behaviour (`closed_relay_outside_relay_mesh`), because the relay and relay-mesh state are already updated when
/// the swarm event arrives. A keep-alive timeout of the last connection of a relay-mesh member or of a peer that is
/// not a relay, and every other cause, are [`ConnectionClosedLog::Error`], which carries the cause for the log line.
fn connection_closed_log<E>(
    cause: Option<&ConnectionError<E>>,
    remaining: u32,
    relay_outside_mesh: bool,
) -> ConnectionClosedLog<'_, E> {
    match cause {
        None => ConnectionClosedLog::Clean,
        Some(ConnectionError::KeepAliveTimeout) if remaining > 0 => ConnectionClosedLog::IdleDuplicate,
        Some(ConnectionError::KeepAliveTimeout) if relay_outside_mesh => ConnectionClosedLog::IdleRelayOutsideMesh,
        Some(cause) => ConnectionClosedLog::Error(cause),
    }
}

/// The source IP of an incoming connection, if its address carries one.
fn source_ip(address: &Multiaddr) -> Option<IpAddr> {
    address.iter().find_map(|protocol| match protocol {
        Protocol::Ip4(ip) => Some(IpAddr::V4(ip)),
        Protocol::Ip6(ip) => Some(IpAddr::V6(ip)),
        _ => None,
    })
}

/// Rate limits and back-off of the connection failure log lines (CRD leaves the logging to the implementation).
#[derive(Default)]
struct ConnectionFailureLogs {
    outgoing: DialFailureBackoff,
    incoming: ConnectionFailureLog<Option<IpAddr>>,
}

impl ConnectionFailureLogs {
    /// An outgoing connection failure is logged at WARN with a back-off per address (see
    /// [`OUTGOING_FAILURE_WARN_GAPS`]), at DEBUG otherwise. The count, when present, is the number of DEBUG-level
    /// failures since the last WARN, for the suffix of a later WARN line.
    fn outgoing_level(&mut self, peer_id: Option<PeerId>, error: &DialError, now: Instant) -> (Level, Option<u32>) {
        self.outgoing.level(peer_id, dial_failure_keys(peer_id, error), now)
    }

    /// An incoming transport negotiation failure is logged at INFO at most once per source IP per hour, at DEBUG
    /// otherwise. Other incoming failures stay at WARN.
    fn incoming_level(&mut self, send_back_addr: &Multiaddr, error: &ListenError, now: Instant) -> Level {
        match error {
            ListenError::Transport(_) => self.incoming.level([source_ip(send_back_addr)], now, Level::Info),
            _ => Level::Warn,
        }
    }
}

/// `relay_outside_mesh` is whether a `SwarmEvent::ConnectionClosed` closed the last connection to a connected relay
/// that was not in the relay mesh (CRD ch.28 R27b); see [`connection_closed_log`].
fn log_swarm_event<TBehaviourOutEvent, THandlerErr>(
    event: &SwarmEvent<TBehaviourOutEvent, THandlerErr>,
    failure_logs: &mut ConnectionFailureLogs,
    relay_outside_mesh: bool,
) where
    TBehaviourOutEvent: std::fmt::Debug,
    THandlerErr: std::fmt::Debug,
{
    match event {
        SwarmEvent::ConnectionEstablished {
            peer_id,
            endpoint,
            num_established,
            concurrent_dial_errors,
            ..
        } => {
            info!(
                "P2P connection established with peer {} via {:?}; total connections to peer: {}",
                peer_id, endpoint, num_established
            );
            // A connection in either direction ends the back-off of the failures recorded for the peer.
            let dialed = match endpoint {
                ConnectedPoint::Dialer { address, .. } => Some(address),
                ConnectedPoint::Listener { .. } => None,
            };
            failure_logs.outgoing.forget_peer(*peer_id, dialed);
            if let Some(errors) = concurrent_dial_errors {
                for (addr, error) in errors {
                    warn!(
                        "P2P concurrent dial attempt to peer {} at {} failed before successful connection: {}",
                        peer_id, addr, error
                    );
                }
            }
        },
        SwarmEvent::ConnectionClosed {
            peer_id,
            endpoint,
            num_established,
            cause,
            ..
        } => match connection_closed_log(cause.as_ref(), *num_established, relay_outside_mesh) {
            ConnectionClosedLog::IdleDuplicate => info!(
                "P2P idle connection to peer {} via {:?} closed (KeepAliveTimeout); remaining connections to peer: {}",
                peer_id, endpoint, num_established
            ),
            ConnectionClosedLog::IdleRelayOutsideMesh => info!(
                "P2P idle connection to peer {} via {:?} closed (KeepAliveTimeout); the peer is a relay outside the relay \
                 mesh; remaining connections to peer: {}",
                peer_id, endpoint, num_established
            ),
            ConnectionClosedLog::Error(cause) => warn!(
                "P2P connection to peer {} via {:?} closed with error: {:?}; remaining connections to peer: {}",
                peer_id, endpoint, cause, num_established
            ),
            ConnectionClosedLog::Clean => info!(
                "P2P connection to peer {} via {:?} closed cleanly; remaining connections to peer: {}",
                peer_id, endpoint, num_established
            ),
        },
        SwarmEvent::IncomingConnection {
            local_addr,
            send_back_addr,
            ..
        } => debug!(
            "P2P incoming connection attempt on {} from {}",
            local_addr, send_back_addr
        ),
        SwarmEvent::IncomingConnectionError {
            local_addr,
            send_back_addr,
            error,
            ..
        } => {
            let level = failure_logs.incoming_level(send_back_addr, error, Instant::now());
            log::log!(
                level,
                "P2P incoming connection failed on {} from {}: {}",
                local_addr,
                send_back_addr,
                error
            );
        },
        SwarmEvent::OutgoingConnectionError { peer_id, error, .. } => {
            let (level, suppressed) = failure_logs.outgoing_level(*peer_id, error, Instant::now());
            log::log!(
                level,
                "{}",
                outgoing_failure_line(*peer_id, &outgoing_failure_text(error), suppressed)
            );
        },
        SwarmEvent::NewListenAddr { listener_id, address } => {
            info!("P2P listener {:?} is listening on {}", listener_id, address);
        },
        SwarmEvent::ExpiredListenAddr { listener_id, address } => {
            info!("P2P listener {:?} address expired: {}", listener_id, address);
        },
        SwarmEvent::ListenerClosed {
            listener_id,
            addresses,
            reason,
        } => match reason {
            Ok(()) => info!(
                "P2P listener {:?} closed cleanly; addresses: {:?}",
                listener_id, addresses
            ),
            Err(e) => warn!(
                "P2P listener {:?} closed with error {}; addresses: {:?}",
                listener_id, e, addresses
            ),
        },
        SwarmEvent::ListenerError { listener_id, error } => {
            warn!("P2P listener {:?} reported non-fatal error: {}", listener_id, error);
        },
        SwarmEvent::Dialing { peer_id, .. } => {
            debug!("P2P dialing peer {:?}", peer_id);
        },
        other => debug!("Swarm event {:?}", other),
    }
}

/// DER-encoded WSS server key and certificate chain.
pub struct WssCerts {
    pub server_priv_key: Vec<u8>,
    pub certs: Vec<Vec<u8>>,
}

pub enum NodeType {
    Light {
        network_ports: NetworkPorts,
        /// `p2p_resolve_peer_hostnames` (CRD ch.28 R8c item 10, decision BH).
        resolve_peer_hostnames: bool,
        /// `p2p_allow_private_addresses` (CRD ch.28 R8c item 8, decision BH).
        allow_private_addresses: bool,
    },
    LightInMemory,
    Relay {
        ip: IpAddr,
        network_ports: NetworkPorts,
        wss_certs: Option<WssCerts>,
        /// `p2p_resolve_peer_hostnames` (CRD ch.28 R8c item 10, decision BH).
        resolve_peer_hostnames: bool,
        /// `p2p_allow_private_addresses` (CRD ch.28 R8c item 8, decision BH).
        allow_private_addresses: bool,
    },
    RelayInMemory {
        port: u64,
    },
}

impl NodeType {
    pub fn to_network_info(&self) -> NetworkInfo {
        match self {
            NodeType::Light { network_ports, .. } | NodeType::Relay { network_ports, .. } => NetworkInfo::Distributed {
                network_ports: *network_ports,
            },
            NodeType::LightInMemory | NodeType::RelayInMemory { .. } => NetworkInfo::InMemory,
        }
    }

    pub fn is_relay(&self) -> bool { matches!(self, NodeType::Relay { .. } | NodeType::RelayInMemory { .. }) }

    /// The flags `p2p_resolve_peer_hostnames` and `p2p_allow_private_addresses` (CRD ch.28 R8c items 10 and 8,
    /// decision BH). An in-memory node has no hostnames to look up, so both are `false` for it.
    fn peer_address_settings(&self) -> (bool, bool) {
        match self {
            NodeType::Light {
                resolve_peer_hostnames,
                allow_private_addresses,
                ..
            }
            | NodeType::Relay {
                resolve_peer_hostnames,
                allow_private_addresses,
                ..
            } => (*resolve_peer_hostnames, *allow_private_addresses),
            NodeType::LightInMemory | NodeType::RelayInMemory { .. } => (false, false),
        }
    }

    pub fn wss_certs(&self) -> Option<&WssCerts> {
        match self {
            NodeType::Relay { wss_certs, .. } => wss_certs.as_ref(),
            _ => None,
        }
    }
}

/// Creates and spawns new AdexBehaviour Swarm returning:
/// 1. tx to send control commands
/// 2. rx emitting gossip events to processing side
/// 3. our peer_id
/// 4. abort handle to stop the P2P processing fut.
pub async fn spawn_gossipsub(
    force_key: Option<[u8; 32]>,
    spawn_fn: fn(Box<dyn Future<Output = ()> + Send + Unpin + 'static>) -> (),
    to_dial: Vec<RelayAddress>,
    node_type: NodeType,
    on_poll: impl Fn(&AtomicDexSwarm) + Send + 'static,
) -> Result<(Sender<AdexBehaviourCmd>, AdexEventRx, PeerId, AbortHandle), AdexBehaviourError> {
    spawn_gossipsub_with_guards(
        force_key,
        spawn_fn,
        to_dial,
        node_type,
        on_poll,
        RedialGuardConfig::default(),
    )
    .await
}

/// [`spawn_gossipsub`] with the timings of the redial guards (CRD ch.28 R27a) and of the maintenance tick set by the
/// caller. A test shortens them; production uses the default.
async fn spawn_gossipsub_with_guards(
    force_key: Option<[u8; 32]>,
    spawn_fn: fn(Box<dyn Future<Output = ()> + Send + Unpin + 'static>) -> (),
    to_dial: Vec<RelayAddress>,
    node_type: NodeType,
    on_poll: impl Fn(&AtomicDexSwarm) + Send + 'static,
    guard_config: RedialGuardConfig,
) -> Result<(Sender<AdexBehaviourCmd>, AdexEventRx, PeerId, AbortHandle), AdexBehaviourError> {
    let (result_tx, result_rx) = futures::channel::oneshot::channel();
    let fut = async move {
        let result = start_gossipsub(force_key, spawn_fn, to_dial, node_type, on_poll, guard_config);
        result_tx.send(result).unwrap();
    };

    // `Libp2p` must be spawned on the tokio runtime
    SWARM_RUNTIME.spawn(fut);
    result_rx.await.expect("Fatal error on starting gossipsub")
}

/// Creates and spawns new AdexBehaviour Swarm returning:
/// 1. tx to send control commands
/// 2. rx emitting gossip events to processing side
/// 3. our peer_id
/// 4. abort handle to stop the P2P processing fut
///
/// Prefer using [`spawn_gossipsub`] to make sure the Swarm is initialized and spawned on the same runtime.
/// Otherwise, you can face the following error:
/// `panicked at 'there is no reactor running, must be called from the context of a Tokio 1.x runtime'`.
#[allow(clippy::too_many_arguments)]
fn start_gossipsub(
    force_key: Option<[u8; 32]>,
    spawn_fn: fn(Box<dyn Future<Output = ()> + Send + Unpin + 'static>) -> (),
    to_dial: Vec<RelayAddress>,
    node_type: NodeType,
    on_poll: impl Fn(&AtomicDexSwarm) + Send + 'static,
    guard_config: RedialGuardConfig,
) -> Result<(Sender<AdexBehaviourCmd>, AdexEventRx, PeerId, AbortHandle), AdexBehaviourError> {
    let i_am_relay = node_type.is_relay();
    let mut rng = rand::thread_rng();
    let local_key = generate_ed25519_keypair(&mut rng, force_key);
    let local_peer_id = PeerId::from(local_key.public());
    info!("Local peer id: {:?}", local_peer_id);

    let network_info = node_type.to_network_info();
    let transport = match network_info {
        NetworkInfo::InMemory => build_memory_transport(&local_key)?,
        NetworkInfo::Distributed { .. } => build_dns_ws_transport(&local_key, node_type.wss_certs())?,
    };

    let (cmd_tx, mut cmd_rx) = channel(CHANNEL_BUF_SIZE);
    let (mut event_tx, event_rx) = channel(CHANNEL_BUF_SIZE);
    #[cfg(feature = "application")]
    let mut pending_clock_checks: HashMap<PeerId, oneshot::Receiver<PeerResponse>> = HashMap::new();

    let bootstrap = to_dial
        .into_iter()
        .map(|addr| addr.try_to_multiaddr(network_info))
        .collect::<Result<Vec<Multiaddr>, _>>()?;

    // Mesh-size watermarks per role (R13): relay `(4, 8, 12)`, client `(2, 4, 6)`.
    let (mesh_n_low, mesh_n, mesh_n_high) = if i_am_relay { (4, 8, 12) } else { (2, 4, 6) };
    // The fork's config builder rejects triples where `mesh_outbound_min > mesh_n_low` or
    // `mesh_outbound_min * 2 > mesh_n`, and its default panics for the small client mesh, so it is
    // set explicitly to `mesh_n_low / 2`.
    let mesh_outbound_min = mesh_n_low / 2;

    // Create a Swarm to manage peers and events
    let mut swarm = {
        // To content-address a message, take the hash of its payload plus sequence number and use
        // it as the message id, so duplicate payloads collapse to a single id (R13).
        let message_id_fn = |message: &GossipsubMessage| gossipsub_message_id(&message.data, message.sequence_number);

        // set custom gossipsub
        let gossipsub_config = GossipsubConfigBuilder::default()
            .message_id_fn(message_id_fn)
            .i_am_relay(i_am_relay)
            .mesh_n_low(mesh_n_low)
            .mesh_n(mesh_n)
            .mesh_n_high(mesh_n_high)
            .mesh_outbound_min(mesh_outbound_min)
            // Manual message propagation (R13): the application validates a message and then calls
            // the propagate-message command before it is forwarded.
            .validate_messages()
            // Author authenticity keeps a per-message sequence number without libp2p-level signing;
            // application payloads are signed separately (R16). `Permissive` validation accepts such
            // authored-but-unsigned messages.
            .validation_mode(ValidationMode::Permissive)
            .max_transmit_size(1024 * 1024 - 100)
            .build()
            .expect("valid gossipsub config");
        // build a gossipsub network behaviour
        let gossipsub = Gossipsub::new(MessageAuthenticity::Author(local_peer_id), gossipsub_config)
            .expect("initialising gossipsub behaviour");

        let floodsub = Floodsub::new(local_peer_id, true);

        let (resolve_peer_hostnames, allow_private_addresses) = node_type.peer_address_settings();
        let peers_exchange = PeersExchange::new(network_info, local_peer_id)
            .with_address_settings(resolve_peer_hostnames, allow_private_addresses);

        // build a request-response network behaviour
        let request_response = build_request_response_behaviour();

        // ping wrapper that force-disconnects a peer after consecutive failures
        let ping = AdexPing::new();

        let adex_behavior = AtomicDexBehaviour {
            gossipsub,
            floodsub,
            request_response,
            peers_exchange,
            ping,
        };
        libp2p::swarm::SwarmBuilder::with_executor(transport, adex_behavior, local_peer_id, &*SWARM_RUNTIME).build()
    };
    swarm
        .behaviour_mut()
        .floodsub
        .subscribe(FloodsubTopic::new(PEERS_TOPIC.to_owned()));

    match node_type {
        NodeType::Relay {
            ip,
            network_ports,
            wss_certs,
            ..
        } => {
            let dns_addr: Multiaddr = format!("/ip4/{}/tcp/{}", ip, network_ports.tcp).parse().unwrap();
            listen_on_addr(&mut swarm, dns_addr)?;
            if wss_certs.is_some() {
                let wss_addr: Multiaddr = format!("/ip4/{}/tcp/{}/wss", ip, network_ports.wss).parse().unwrap();
                listen_on_addr(&mut swarm, wss_addr)?;
            }
        },
        NodeType::RelayInMemory { port } => {
            let memory_addr: Multiaddr = format!("/memory/{}", port).parse().unwrap();
            listen_on_addr(&mut swarm, memory_addr)?;
        },
        _ => (),
    }

    // The start-up dials count for the dial guard (CRD ch.28 R27a item 1).
    let mut guards = RedialGuards::new(guard_config);
    let startup = Instant::now();
    for relay in bootstrap.choose_multiple(&mut rng, mesh_n) {
        dial_bootstrap_addr(&mut swarm, &mut guards, relay.clone(), "initial bootstrap", startup);
    }

    let mut check_connected_relays_interval = Interval::new_at(Instant::now() + guard_config.tick, guard_config.tick);
    let mut announce_interval = Interval::new_at(Instant::now() + ANNOUNCE_INITIAL_DELAY, ANNOUNCE_INTERVAL);
    let mut listening = false;
    let mut failure_logs = ConnectionFailureLogs::default();
    // The configured bootstrap addresses, compared without a trailing `/p2p/<peer id>`: never held off (CRD ch.28 R27d
    // item 5).
    let bootstrap_bare: std::collections::HashSet<Multiaddr> = bootstrap.iter().map(strip_p2p_suffix).collect();
    let polling_fut = poll_fn(move |cx: &mut Context| {
        loop {
            match cmd_rx.poll_next_unpin(cx) {
                Poll::Ready(Some(cmd)) => AtomicDexBehaviour::process_cmd(&mut swarm, spawn_fn, cmd),
                Poll::Ready(None) => return Poll::Ready(()),
                Poll::Pending => break,
            }
        }

        loop {
            // The peer-list request of the peers-exchange behaviour is aimed at a connected relay (CRD ch.28 R27d
            // item 4), so it is given the relays that are connected now.
            let relays = swarm.behaviour().gossipsub.connected_relays();
            swarm.behaviour_mut().peers_exchange.set_connected_relays(relays);
            match swarm.poll_next_unpin(cx) {
                Poll::Ready(Some(event)) => {
                    // The gossipsub behaviour already dropped the peer from its relay state (CRD ch.28 R27b).
                    let relay_outside_mesh = match &event {
                        SwarmEvent::ConnectionClosed {
                            peer_id,
                            num_established: 0,
                            ..
                        } => swarm.behaviour().gossipsub.closed_relay_outside_relay_mesh(peer_id),
                        _ => false,
                    };
                    log_swarm_event(&event, &mut failure_logs, relay_outside_mesh);
                    // The peer that an outbound connection reaches belongs to the bootstrap address that was dialed
                    // (CRD ch.28 R27a item 2). The connection is matched by its ID, not by its address.
                    match &event {
                        SwarmEvent::ConnectionEstablished {
                            peer_id,
                            connection_id,
                            endpoint,
                            ..
                        } if endpoint.is_dialer() => {
                            guards.seeds.connection_established(*connection_id, *peer_id);
                            guards
                                .early
                                .connection_established(*connection_id, *peer_id, Instant::now());
                            // A connection dialed through an address clears its hold-off (CRD ch.28 R27d item 3).
                            if let Some(address) = dialed_address(endpoint) {
                                swarm
                                    .behaviour_mut()
                                    .peers_exchange
                                    .holdoff_mut()
                                    .record_success(address);
                            }
                        },
                        // How a dialed connection ended decides whether its address may be dialed again early (CRD
                        // ch.28 R27a item 1a). The ping safeguard recorded its close in the ping behaviour and the
                        // stuck-peer close in gossipsub, each of which is asked for every closed connection so that
                        // no mark outlives its connection; the other closes of this node were recorded by their call
                        // sites.
                        SwarmEvent::ConnectionClosed {
                            connection_id, cause, ..
                        } => {
                            let closed_by_ping = swarm.behaviour_mut().ping.take_ping_close(*connection_id);
                            let closed_by_stuck = swarm.behaviour_mut().gossipsub.take_stuck_close(*connection_id);
                            if let Some(closed) = guards.early.connection_closed(
                                *connection_id,
                                cause.as_ref(),
                                closed_by_ping,
                                closed_by_stuck,
                                Instant::now(),
                            ) {
                                debug!(
                                    "P2P connection dialed at {} lasted {:?} and ended on {:?}; early redial {}",
                                    closed.address,
                                    closed.lifetime,
                                    closed.cause,
                                    if closed.early_redial_allowed {
                                        "allowed"
                                    } else {
                                        "not allowed"
                                    }
                                );
                            }
                        },
                        SwarmEvent::OutgoingConnectionError {
                            connection_id,
                            peer_id,
                            error,
                        } => {
                            guards.seeds.dial_failed(*connection_id);
                            guards.early.dial_ended(*connection_id);
                            // The addresses of a configured bootstrap address and of the peer it reached are never
                            // held off (CRD ch.28 R27d item 5).
                            let is_exempt = |address: &Multiaddr| {
                                let behaviour = swarm.behaviour_mut();
                                bootstrap_bare.contains(&strip_p2p_suffix(address))
                                    || peer_id.is_some_and(|peer| guards.seeds.is_seed_peer(&peer))
                                    || guards.seeds.seed_peers().any(|seed| {
                                        behaviour.peers_exchange.has_stored_address(seed, address)
                                            || address.iter().last().is_some_and(|last| last == Protocol::P2p(*seed))
                                    })
                            };
                            let counted = counting_failure_addresses(error, is_exempt);
                            record_counting_failures(
                                swarm.behaviour_mut().peers_exchange.holdoff_mut(),
                                &counted,
                                Instant::now(),
                            );
                        },
                        _ => {},
                    }
                    match event {
                        SwarmEvent::Behaviour(behaviour_event) => {
                            handle_behaviour_event(&mut swarm, &mut event_tx, behaviour_event)
                        },
                        #[cfg(feature = "application")]
                        SwarmEvent::ConnectionEstablished { peer_id, .. } => {
                            AtomicDexBehaviour::request_peer_clock_check(
                                &mut swarm,
                                &mut pending_clock_checks,
                                peer_id,
                            );
                        },
                        // A dial of an address stored for `peer` reached another peer: the stored address is stale
                        // (CRD ch.28 R8c item 6).
                        SwarmEvent::OutgoingConnectionError {
                            peer_id: Some(peer),
                            error: DialError::WrongPeerId { endpoint, .. },
                            ..
                        } => {
                            debug!(
                                "Removing the stale address {} of peer {} from peers exchange",
                                endpoint.get_remote_address(),
                                peer
                            );
                            swarm
                                .behaviour_mut()
                                .peers_exchange
                                .remove_stale_address(&peer, endpoint.get_remote_address());
                        },
                        _ => {},
                    }
                },
                Poll::Ready(None) => return Poll::Ready(()),
                Poll::Pending => break,
            }
        }

        #[cfg(feature = "application")]
        AtomicDexBehaviour::process_pending_clock_checks(&mut swarm, &mut pending_clock_checks, &mut guards, cx);

        if swarm.behaviour().gossipsub.is_relay() {
            while let Poll::Ready(Some(())) = announce_interval.poll_next_unpin(cx) {
                announce_my_addresses(&mut swarm);
            }
        }

        while let Poll::Ready(Some(())) = check_connected_relays_interval.poll_next_unpin(cx) {
            maintain_connection_to_relays(&mut swarm, &bootstrap, &mut guards, Instant::now());
        }

        if !listening && i_am_relay {
            for listener in Swarm::listeners(&swarm) {
                info!("Listening on {}", listener);
                listening = true;
            }
        }
        on_poll(&swarm);
        Poll::Pending
    });

    let (polling_fut, abort_handle) = abortable(polling_fut);
    SWARM_RUNTIME.spawn(polling_fut);

    Ok((cmd_tx, event_rx, local_peer_id, abort_handle))
}

#[cfg(target_arch = "wasm32")]
fn build_dns_ws_transport(
    keypair: &identity::Keypair,
    _wss_certs: Option<&WssCerts>,
) -> Result<BoxedTransport<(PeerId, libp2p::core::muxing::StreamMuxerBox)>, AdexBehaviourError> {
    let websocket = libp2p::wasm_ext::ffi::websocket_transport();
    let transport = libp2p::wasm_ext::ExtTransport::new(websocket);
    upgrade_transport(transport, keypair)
}

#[cfg(not(target_arch = "wasm32"))]
fn build_dns_ws_transport(
    keypair: &identity::Keypair,
    wss_certs: Option<&WssCerts>,
) -> Result<BoxedTransport<(PeerId, libp2p::core::muxing::StreamMuxerBox)>, AdexBehaviourError> {
    use libp2p::websocket::tls as libp2p_tls;

    use crate::resolving_transport::ResolvingTransport;

    // The names of the addresses this transport dials are looked up through the node's resolver (CRD ch.28 R0b and
    // R18, ch.45 R45.6B.9 item 1), not through the transport library's own DNS layer. The TCP transport is not `Clone`
    // in the 0.52 API, so a fresh instance is built for the plain and the WebSocket paths. The WebSocket layer sits on
    // top of the resolving one, so a `/wss` dial keeps the hostname for its TLS check.
    let new_dns_tcp = || {
        let tcp = libp2p::tcp::tokio::Transport::new(libp2p::tcp::Config::new().nodelay(true));
        ResolvingTransport::new(tcp)
    };

    let dns_tcp = new_dns_tcp();
    let mut ws_dns_tcp = libp2p::websocket::WsConfig::new(new_dns_tcp());

    if let Some(certs) = wss_certs {
        let server_priv_key = libp2p_tls::PrivateKey::new(certs.server_priv_key.clone())
            .map_err(|e| AdexBehaviourError::WssConfig(e.to_string()))?;
        let certs = certs
            .certs
            .iter()
            .map(|cert| libp2p_tls::Certificate::new(cert.clone()));
        let wss_config = libp2p_tls::Config::new(server_priv_key, certs)
            .map_err(|e| AdexBehaviourError::WssConfig(e.to_string()))?;
        ws_dns_tcp.set_tls_config(wss_config);
    }

    let transport = dns_tcp.or_transport(ws_dns_tcp);
    upgrade_transport(transport, keypair)
}

fn build_memory_transport(
    keypair: &identity::Keypair,
) -> Result<BoxedTransport<(PeerId, libp2p::core::muxing::StreamMuxerBox)>, AdexBehaviourError> {
    let transport = libp2p::core::transport::MemoryTransport::default();
    upgrade_transport(transport, keypair)
}

/// Set up an encrypted Transport over the Yamux protocol.
///
/// The connection upgrade pipeline is uniform across targets (R20): multistream-select V1, Noise
/// XX security, yamux stream multiplexing, and a 20-second upgrade timeout.
fn upgrade_transport<T>(
    transport: T,
    keypair: &identity::Keypair,
) -> Result<BoxedTransport<(PeerId, libp2p::core::muxing::StreamMuxerBox)>, AdexBehaviourError>
where
    T: Transport + Send + Sync + Unpin + 'static,
    T::Output: futures::AsyncRead + futures::AsyncWrite + Unpin + Send + 'static,
    T::ListenerUpgrade: Send,
    T::Dial: Send,
    T::Error: Send + Sync + 'static,
{
    let noise_config = noise::Config::new(keypair).map_err(noise_error_to_behaviour_error)?;
    Ok(transport
        .upgrade(libp2p::core::upgrade::Version::V1)
        .authenticate(noise_config)
        .multiplex(libp2p::yamux::Config::default())
        .timeout(TRANSPORT_UPGRADE_TIMEOUT)
        .map_err(erase_timeout_error)
        .map(|(peer, muxer), _| (peer, libp2p::core::muxing::StreamMuxerBox::new(muxer)))
        .boxed())
}

fn noise_error_to_behaviour_error(e: noise::Error) -> AdexBehaviourError {
    AdexBehaviourError::NoiseConfig(e.to_string())
}

fn generate_ed25519_keypair<R: Rng>(rng: &mut R, force_key: Option<[u8; 32]>) -> identity::Keypair {
    let mut raw_key = match force_key {
        Some(key) => key,
        None => {
            let mut key = [0; 32];
            rng.fill_bytes(&mut key);
            key
        },
    };
    identity::Keypair::ed25519_from_bytes(&mut raw_key).expect("Secret length is 32 bytes")
}

/// Request the peers sequential until a `PeerResponse::Ok()` will not be received.
async fn request_any_peer(
    peers: Vec<PeerId>,
    request_data: Vec<u8>,
    request_response_tx: RequestResponseSender,
    response_tx: oneshot::Sender<Option<(PeerId, Vec<u8>)>>,
) {
    debug!("start request_any_peer loop: peers {}", peers.len());
    for peer in peers {
        match request_one_peer(peer, request_data.clone(), request_response_tx.clone()).await {
            PeerResponse::Ok { res } => {
                debug!("Received a response from peer {:?}, stop the request loop", peer);
                if response_tx.send(Some((peer, res))).is_err() {
                    error!("Response oneshot channel was closed");
                }
                return;
            },
            PeerResponse::None => {
                debug!("Received None from peer {:?}, request next peer", peer);
            },
            PeerResponse::Err { err } | PeerResponse::LocalErr { err, .. } => {
                error!("Error on request {:?} peer: {:?}. Request next peer", peer, err);
            },
        };
    }

    debug!("None of the peers responded to the request");
    if response_tx.send(None).is_err() {
        error!("Response oneshot channel was closed");
    };
}

/// Request the peers and collect all their responses.
async fn request_peers(
    peers: Vec<PeerId>,
    request_data: Vec<u8>,
    request_response_tx: RequestResponseSender,
    response_tx: oneshot::Sender<Vec<(PeerId, AdexResponse)>>,
) {
    debug!("start request_any_peer loop: peers {}", peers.len());
    let mut futures = Vec::with_capacity(peers.len());
    for peer in peers {
        let request_data = request_data.clone();
        let request_response_tx = request_response_tx.clone();
        futures.push(async move {
            let response = request_one_peer(peer, request_data, request_response_tx).await;
            (peer, response)
        })
    }

    let responses = join_all(futures)
        .await
        .into_iter()
        .map(|(peer_id, res)| {
            let res: AdexResponse = res.into();
            (peer_id, res)
        })
        .collect();

    if response_tx.send(responses).is_err() {
        error!("Response oneshot channel was closed");
    };
}

async fn request_one_peer(peer: PeerId, req: Vec<u8>, mut request_response_tx: RequestResponseSender) -> PeerResponse {
    // Use the internal receiver to receive a response to this request.
    let (internal_response_tx, internal_response_rx) = oneshot::channel();
    let request = PeerRequest { req };
    request_response_tx
        .send((peer, request, internal_response_tx))
        .await
        .unwrap();

    match internal_response_rx.await {
        Ok(response) => response,
        // The pending request was dropped without an answer: the local timeout expired.
        Err(e) => PeerResponse::LocalErr {
            kind: LocalFailure::Timeout,
            err: format!("Error on request the peer {:?}: \"{:?}\". Request next peer", peer, e),
        },
    }
}

#[cfg(all(test, feature = "application"))]
mod application_tests {
    use super::{AtomicDexBehaviour, NetworkInfoRequest, PeerClockCheck, PeerResponse, WireP2PRequest};
    use crate::encode_message;

    #[test]
    fn is_peer_clock_check_passed_accepts_small_diff() {
        let now = AtomicDexBehaviour::current_utc_timestamp_secs();
        let encoded = encode_message(&(now.saturating_sub(1))).unwrap();
        let response = PeerResponse::Ok { res: encoded };
        assert!(matches!(
            AtomicDexBehaviour::peer_clock_check_result(response),
            PeerClockCheck::Passed
        ));
    }

    #[test]
    fn is_peer_clock_check_passed_rejects_malformed_payload() {
        let response = PeerResponse::Ok {
            res: vec![1_u8, 2_u8, 3_u8],
        };
        assert!(matches!(
            AtomicDexBehaviour::peer_clock_check_result(response),
            PeerClockCheck::Failed
        ));
    }

    #[test]
    fn peer_clock_check_inconclusive_on_protocol_failure() {
        assert!(matches!(
            AtomicDexBehaviour::peer_clock_check_result(PeerResponse::None),
            PeerClockCheck::Inconclusive
        ));
        assert!(matches!(
            AtomicDexBehaviour::peer_clock_check_result(PeerResponse::Err {
                err: "unsupported".into()
            }),
            PeerClockCheck::Inconclusive
        ));
    }

    #[test]
    fn network_info_request_roundtrip() {
        let encoded = encode_message(&NetworkInfoRequest::CurrentTimestamp).unwrap();
        let decoded: NetworkInfoRequest = crate::decode_message(&encoded).unwrap();
        assert!(matches!(decoded, NetworkInfoRequest::CurrentTimestamp));
    }

    #[test]
    fn wire_p2p_request_roundtrip() {
        let encoded = encode_message(&WireP2PRequest::NetworkInfo(NetworkInfoRequest::CurrentTimestamp)).unwrap();
        let decoded: WireP2PRequest = crate::decode_message(&encoded).unwrap();
        assert!(matches!(
            decoded,
            WireP2PRequest::NetworkInfo(NetworkInfoRequest::CurrentTimestamp)
        ));
    }

    #[test]
    fn t4a_a_requests_pass_the_check_within_half_the_bound() {
        use common::msgpack_bounds::{check_msgpack_bounds, max_nesting_depth, MAX_PEER_NESTING};
        for encoded in [
            encode_message(&NetworkInfoRequest::CurrentTimestamp).unwrap(),
            encode_message(&WireP2PRequest::NetworkInfo(NetworkInfoRequest::CurrentTimestamp)).unwrap(),
        ] {
            assert_eq!(check_msgpack_bounds(&encoded), Ok(encoded.len()));
            assert!(max_nesting_depth(&encoded) <= MAX_PEER_NESTING / 2);
        }
    }

    #[test]
    fn detects_timestamp_in_both_wire_shapes() {
        let wrapped = encode_message(&WireP2PRequest::NetworkInfo(NetworkInfoRequest::CurrentTimestamp)).unwrap();
        let bare = encode_message(&NetworkInfoRequest::CurrentTimestamp).unwrap();

        assert!(AtomicDexBehaviour::is_current_timestamp_request(&wrapped));
        assert!(AtomicDexBehaviour::is_current_timestamp_request(&bare));
    }
}

/// CRD ch.28 R27d items 1, 3 and 5: which dial results feed the hold-off record.
#[cfg(test)]
mod holdoff_feeding_tests {
    use super::{counting_failure_addresses, dialed_address, record_counting_failures, ErasedTransportError};
    use crate::redial_guard::{UnreachableHoldoff, HOLDOFF_FIRST};
    use libp2p::core::transport::{timeout::TransportTimeoutError, TransportError};
    use libp2p::core::{ConnectedPoint, Endpoint, Multiaddr};
    use libp2p::swarm::DialError;
    use std::io::{Error, ErrorKind};
    use wasm_timer::Instant;

    fn address(n: u8) -> Multiaddr { format!("/ip4/203.0.113.{}/tcp/42845", n).parse().unwrap() }

    fn failure(kind: ErrorKind) -> TransportError<Error> { TransportError::Other(Error::from(kind)) }

    fn no_answer() -> TransportError<Error> {
        TransportError::Other(Error::other(TransportTimeoutError::<ErasedTransportError>::Timeout))
    }

    #[test]
    fn refused_no_answer_and_timed_out_count_and_other_causes_do_not() {
        let error = DialError::Transport(vec![
            (address(1), failure(ErrorKind::ConnectionRefused)),
            (address(2), no_answer()),
            (address(3), failure(ErrorKind::TimedOut)),
            (address(4), failure(ErrorKind::ConnectionReset)),
        ]);
        assert_eq!(counting_failure_addresses(&error, |_| false), vec![
            address(1),
            address(2),
            address(3)
        ]);
        assert!(counting_failure_addresses(&DialError::Aborted, |_| false).is_empty());
        assert!(counting_failure_addresses(&DialError::NoAddresses, |_| false).is_empty());
    }

    #[test]
    fn a_failure_with_another_cause_neither_counts_nor_resets() {
        let start = Instant::now();
        let mut record = UnreachableHoldoff::default();
        let refused = DialError::Transport(vec![(address(1), failure(ErrorKind::ConnectionRefused))]);
        let other = DialError::Transport(vec![(address(1), failure(ErrorKind::ConnectionReset))]);
        record_counting_failures(&mut record, &counting_failure_addresses(&refused, |_| false), start);
        record_counting_failures(&mut record, &counting_failure_addresses(&other, |_| false), start);
        assert!(!record.is_held_off(&address(1), start));
        record_counting_failures(&mut record, &counting_failure_addresses(&refused, |_| false), start);
        assert!(record.is_held_off(&address(1), start));
        assert!(!record.is_held_off(&address(1), start + HOLDOFF_FIRST));
    }

    #[test]
    fn an_exempt_address_is_never_recorded() {
        let start = Instant::now();
        let mut record = UnreachableHoldoff::default();
        let error = DialError::Transport(vec![
            (address(1), failure(ErrorKind::ConnectionRefused)),
            (address(2), failure(ErrorKind::ConnectionRefused)),
        ]);
        for _ in 0..3 {
            let counted = counting_failure_addresses(&error, |a| *a == address(1));
            assert_eq!(counted, vec![address(2)]);
            record_counting_failures(&mut record, &counted, start);
        }
        assert!(!record.is_held_off(&address(1), start));
        assert!(record.is_held_off(&address(2), start));
    }

    #[test]
    fn a_dialed_connection_clears_and_a_listener_connection_does_not() {
        let start = Instant::now();
        let mut record = UnreachableHoldoff::default();
        let error = DialError::Transport(vec![(address(1), failure(ErrorKind::TimedOut))]);
        let counted = counting_failure_addresses(&error, |_| false);
        record_counting_failures(&mut record, &counted, start);
        record_counting_failures(&mut record, &counted, start);
        assert!(record.is_held_off(&address(1), start));

        let listener = ConnectedPoint::Listener {
            local_addr: address(9),
            send_back_addr: address(1),
        };
        assert_eq!(dialed_address(&listener), None);
        let dialer = ConnectedPoint::Dialer {
            address: address(1),
            role_override: Endpoint::Dialer,
        };
        let dialed = dialed_address(&dialer).expect("a dialer endpoint names the dialed address");
        record.record_success(dialed);
        assert!(!record.is_held_off(&address(1), start));
    }
}

#[cfg(test)]
mod connection_failure_log_tests {
    #[cfg(not(target_arch = "wasm32"))]
    use super::build_dns_ws_transport;
    use super::{connection_closed_log, dial_failure_cause, dial_failure_keys, outgoing_failure_line,
                outgoing_failure_text, ConnectionClosedLog, ConnectionFailureLog, ConnectionFailureLogs,
                DialFailureBackoff, DialFailureCause, DialFailureKey, ErasedTransportError,
                CONNECTION_FAILURE_LOG_INTERVAL, MAX_CONNECTION_FAILURE_LOG_KEYS};
    use libp2p::core::transport::{timeout::TransportTimeoutError, TransportError};
    use libp2p::core::{ConnectedPoint, Endpoint, Multiaddr, Transport};
    use libp2p::swarm::{ConnectionError, DialError, ListenError};
    use libp2p::PeerId;
    use log::Level;
    use std::time::Duration;
    use wasm_timer::Instant;

    fn transport_error(addresses: &[&str]) -> DialError {
        DialError::Transport(
            addresses
                .iter()
                .map(|address| {
                    (
                        address.parse::<Multiaddr>().unwrap(),
                        TransportError::Other(std::io::Error::new(std::io::ErrorKind::TimedOut, "timed out")),
                    )
                })
                .collect(),
        )
    }

    fn incoming_transport_error() -> ListenError {
        ListenError::Transport(TransportError::Other(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "negotiation failed",
        )))
    }

    const HOUR: Duration = Duration::from_secs(3600);

    fn outgoing_levels(
        logs: &mut ConnectionFailureLogs,
        error: &DialError,
        start: Instant,
        minutes: &[u64],
    ) -> Vec<u64> {
        minutes
            .iter()
            .filter(|m| logs.outgoing_level(None, error, start + Duration::from_secs(*m * 60)).0 == Level::Warn)
            .copied()
            .collect()
    }

    /// An address that fails every 10 minutes for 49 h is warned at 0, 1 h, 6 h, 24 h and 48 h only.
    #[test]
    fn outgoing_failure_warn_schedule() {
        let mut logs = ConnectionFailureLogs::default();
        let error = transport_error(&["/ip4/203.0.113.7/tcp/42845"]);
        let minutes: Vec<u64> = (0..=49 * 6).map(|i| i * 10).collect();
        assert_eq!(outgoing_levels(&mut logs, &error, Instant::now(), &minutes), vec![
            0,
            60,
            6 * 60,
            24 * 60,
            48 * 60
        ]);
    }

    /// A pause in the failures does not give a burst: the gap counts from the last WARN.
    #[test]
    fn outgoing_failure_pause_gives_no_burst() {
        let mut logs = ConnectionFailureLogs::default();
        let error = transport_error(&["/ip4/203.0.113.7/tcp/42845"]);
        let start = Instant::now();
        assert_eq!(logs.outgoing_level(None, &error, start).0, Level::Warn);
        assert_eq!(logs.outgoing_level(None, &error, start + 30 * HOUR).0, Level::Warn);
        assert_eq!(
            logs.outgoing_level(None, &error, start + 30 * HOUR + Duration::from_secs(600))
                .0,
            Level::Debug
        );
    }

    /// Two addresses in one error: WARN when either is due; only the due keys advance.
    #[test]
    fn outgoing_failure_two_addresses() {
        let mut logs = ConnectionFailureLogs::default();
        let a = transport_error(&["/ip4/203.0.113.7/tcp/42845"]);
        let both = transport_error(&["/ip4/203.0.113.7/tcp/42845", "/ip4/203.0.113.9/tcp/42845"]);
        let start = Instant::now();
        assert_eq!(logs.outgoing_level(None, &a, start).0, Level::Warn);
        // The second address is new: WARN. The first is not due.
        assert_eq!(
            logs.outgoing_level(None, &both, start + Duration::from_secs(60)).0,
            Level::Warn
        );
        assert_eq!(
            logs.outgoing_level(None, &both, start + Duration::from_secs(120)).0,
            Level::Debug
        );
        // The first is due at 1 h from its first WARN, the second is not due until 1 h 1 min.
        assert_eq!(logs.outgoing_level(None, &both, start + HOUR).0, Level::Warn);
        // The first advanced to step 3 (gap 5 h); the second is due at 1 h 1 min.
        assert_eq!(
            logs.outgoing_level(None, &a, start + HOUR + Duration::from_secs(30)).0,
            Level::Debug
        );
        assert_eq!(
            logs.outgoing_level(None, &both, start + HOUR + Duration::from_secs(60))
                .0,
            Level::Warn
        );
    }

    /// The suffix count is absent on the first WARN and counts the DEBUG failures before a later one.
    #[test]
    fn outgoing_failure_suffix_count() {
        let mut logs = ConnectionFailureLogs::default();
        let error = transport_error(&["/ip4/203.0.113.7/tcp/42845"]);
        let start = Instant::now();
        assert_eq!(logs.outgoing_level(None, &error, start), (Level::Warn, None));
        for i in 1..=5 {
            assert_eq!(
                logs.outgoing_level(None, &error, start + Duration::from_secs(60 * i)),
                (Level::Debug, None)
            );
        }
        assert_eq!(logs.outgoing_level(None, &error, start + HOUR), (Level::Warn, Some(5)));
        assert_eq!(
            logs.outgoing_level(None, &error, start + 2 * HOUR),
            (Level::Debug, None)
        );
        assert_eq!(
            logs.outgoing_level(None, &error, start + 6 * HOUR),
            (Level::Warn, Some(1))
        );
    }

    /// A connection to the peer, dialed or incoming, restarts the schedule; other peers keep theirs.
    #[test]
    fn outgoing_failure_reset_on_connection() {
        let start = Instant::now();
        let peer = PeerId::random();
        let other = PeerId::random();
        let addr = "/ip4/203.0.113.7/tcp/42845";
        let error = transport_error(&[addr]);
        let other_error = transport_error(&["/ip4/203.0.113.8/tcp/42845"]);
        let s = |secs| start + Duration::from_secs(secs);

        for dialed in [true, false] {
            let mut logs = ConnectionFailureLogs::default();
            assert_eq!(logs.outgoing_level(Some(peer), &error, start).0, Level::Warn);
            assert_eq!(logs.outgoing_level(Some(other), &other_error, start).0, Level::Warn);
            assert_eq!(logs.outgoing_level(Some(peer), &error, s(10)).0, Level::Debug);
            let dialed_address: Multiaddr = format!("{}/p2p/{}", addr, peer).parse().unwrap();
            logs.outgoing.forget_peer(peer, dialed.then_some(&dialed_address));
            // First failure again, and the schedule restarts at step 1.
            assert_eq!(logs.outgoing_level(Some(peer), &error, s(20)), (Level::Warn, None));
            assert_eq!(logs.outgoing_level(Some(peer), &error, s(30)).0, Level::Debug);
            assert_eq!(logs.outgoing_level(Some(peer), &error, s(20) + HOUR).0, Level::Warn);
            // The other peer's key is untouched.
            assert_eq!(logs.outgoing_level(Some(other), &other_error, s(40)).0, Level::Debug);
        }

        // The Peer key is forgotten too.
        let mut logs = ConnectionFailureLogs::default();
        assert_eq!(
            logs.outgoing_level(Some(peer), &DialError::Aborted, start).0,
            Level::Warn
        );
        logs.outgoing.forget_peer(peer, None);
        assert_eq!(
            logs.outgoing_level(Some(peer), &DialError::Aborted, s(1)).0,
            Level::Warn
        );
    }

    /// The bare and the /p2p form of an address are one key, and an error without an address is keyed by the peer.
    #[test]
    fn outgoing_failure_keys() {
        let peer = PeerId::random();
        let bare = transport_error(&["/ip4/203.0.113.7/tcp/42845"]);
        let with_peer = transport_error(&[format!("/ip4/203.0.113.7/tcp/42845/p2p/{}", peer).as_str()]);
        assert_eq!(
            dial_failure_keys(None, &bare),
            dial_failure_keys(Some(peer), &with_peer)
        );

        assert_eq!(dial_failure_keys(Some(peer), &DialError::Aborted), vec![
            DialFailureKey::Peer(peer)
        ]);
        assert_eq!(dial_failure_keys(None, &DialError::NoAddresses), vec![
            DialFailureKey::Unknown
        ]);

        let endpoint = ConnectedPoint::Dialer {
            address: format!("/ip4/203.0.113.7/tcp/42845/p2p/{}", peer).parse().unwrap(),
            role_override: Endpoint::Dialer,
        };
        let wrong = DialError::WrongPeerId {
            obtained: PeerId::random(),
            endpoint,
        };
        assert_eq!(dial_failure_keys(Some(peer), &wrong), dial_failure_keys(None, &bare));
    }

    fn timeout_error() -> TransportError<std::io::Error> {
        // The shape the node's transport gives a dial that ends on the upgrade bound: the boxed transport wraps the
        // timeout layer's error in an `io::Error`.
        TransportError::Other(std::io::Error::other(
            TransportTimeoutError::<ErasedTransportError>::Timeout,
        ))
    }

    /// A dial of a closed local port through the node's own transport stack is "connection refused".
    #[cfg(not(target_arch = "wasm32"))]
    #[tokio::test]
    async fn dial_failure_cause_of_a_refused_dial_is_connection_refused() {
        let port = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let keypair = libp2p::identity::Keypair::generate_ed25519();
        let mut transport = build_dns_ws_transport(&keypair, None).unwrap();
        let address: Multiaddr = format!("/ip4/127.0.0.1/tcp/{}", port).parse().unwrap();
        let failure = transport.dial(address.clone()).unwrap().await.err().unwrap();
        let failure = TransportError::Other(failure);
        assert_eq!(dial_failure_cause(&failure), DialFailureCause::Refused);

        let error = DialError::Transport(vec![(address, failure)]);
        assert_eq!(
            outgoing_failure_text(&error),
            format!("/ip4/127.0.0.1/tcp/{}: connection refused", port)
        );
    }

    #[test]
    fn dial_failure_cause_of_the_upgrade_bound_is_no_answer() {
        assert_eq!(dial_failure_cause(&timeout_error()), DialFailureCause::NoAnswer);
        assert_eq!(DialFailureCause::NoAnswer.to_string(), "no answer within 20 s");
    }

    #[test]
    fn dial_failure_cause_of_a_timed_out_io_operation_is_timed_out() {
        let io_timeout = TransportError::Other(std::io::Error::new(std::io::ErrorKind::TimedOut, "os timeout"));
        assert_eq!(dial_failure_cause(&io_timeout), DialFailureCause::TimedOut);
        assert_eq!(DialFailureCause::TimedOut.to_string(), "timed out");
    }

    #[test]
    fn dial_failure_cause_of_another_failure_is_the_library_text() {
        let unsupported: TransportError<std::io::Error> =
            TransportError::MultiaddrNotSupported("/memory/1".parse().unwrap());
        assert_eq!(
            dial_failure_cause(&unsupported),
            DialFailureCause::Other(unsupported.to_string())
        );
        let reset = TransportError::Other(std::io::Error::new(std::io::ErrorKind::ConnectionReset, "reset"));
        assert_eq!(dial_failure_cause(&reset), DialFailureCause::Other(reset.to_string()));
        // A timer error of the timeout layer is not the bound being reached.
        let timer = TransportError::Other(std::io::Error::other(
            TransportTimeoutError::<ErasedTransportError>::TimerError(std::io::Error::other("timer")),
        ));
        assert!(matches!(dial_failure_cause(&timer), DialFailureCause::Other(_)));
    }

    /// The failed addresses of one dial are joined into one text, each named without a trailing `/p2p/<peer id>`
    /// with its cause; other dial errors keep the library's text.
    #[test]
    fn outgoing_failure_text_names_each_address_and_cause() {
        let peer = PeerId::random();
        let refused = TransportError::Other(std::io::Error::from(std::io::ErrorKind::ConnectionRefused));
        let error = DialError::Transport(vec![
            (
                format!("/ip4/203.0.113.7/tcp/42845/p2p/{}", peer).parse().unwrap(),
                refused,
            ),
            ("/ip4/203.0.113.9/tcp/42845".parse().unwrap(), timeout_error()),
        ]);
        assert_eq!(
            outgoing_failure_text(&error),
            "/ip4/203.0.113.7/tcp/42845: connection refused; /ip4/203.0.113.9/tcp/42845: no answer within 20 s"
        );
        assert_eq!(
            outgoing_failure_text(&DialError::Aborted),
            DialError::Aborted.to_string()
        );
    }

    #[test]
    fn outgoing_failure_line_carries_the_count_once() {
        let peer = PeerId::random();
        let text = "a: connection refused; b: no answer within 20 s";
        let plain = outgoing_failure_line(Some(peer), text, None);
        assert_eq!(
            plain,
            format!("P2P outgoing connection failed for peer {:?}: {}", Some(peer), text)
        );
        let counted = outgoing_failure_line(Some(peer), text, Some(7));
        assert_eq!(counted, format!("{} (failures since the last warning: 7)", plain));
        assert_eq!(counted.matches("failures since the last warning").count(), 1);
    }

    /// An incoming transport negotiation failure is logged at INFO once per source IP per hour; other incoming
    /// failures stay at WARN.
    #[test]
    fn incoming_transport_failure_is_reported_once_per_source_ip_per_hour() {
        let mut logs = ConnectionFailureLogs::default();
        let error = incoming_transport_error();
        let from = |address: &str| address.parse::<Multiaddr>().unwrap();
        let start = Instant::now();

        assert_eq!(
            logs.incoming_level(&from("/ip4/198.51.100.5/tcp/50001"), &error, start),
            Level::Info
        );
        // The same IP from another port is the same source.
        assert_eq!(
            logs.incoming_level(
                &from("/ip4/198.51.100.5/tcp/50002"),
                &error,
                start + Duration::from_secs(5)
            ),
            Level::Debug
        );
        assert_eq!(
            logs.incoming_level(
                &from("/ip4/198.51.100.6/tcp/50001"),
                &error,
                start + Duration::from_secs(6)
            ),
            Level::Info
        );
        assert_eq!(
            logs.incoming_level(
                &from("/ip4/198.51.100.5/tcp/50003"),
                &error,
                start + CONNECTION_FAILURE_LOG_INTERVAL
            ),
            Level::Info
        );

        // Other incoming failures are not limited.
        for _ in 0..3 {
            assert_eq!(
                logs.incoming_level(&from("/ip4/198.51.100.5/tcp/50001"), &ListenError::Aborted, start),
                Level::Warn
            );
        }
    }

    /// A keep-alive timeout of a surplus connection is an INFO idle close; the same timeout of the last connection
    /// of a relay-mesh member or of a peer that is not a relay, and every other cause, stay WARN and carry the cause
    /// printed as before; no cause is a clean close.
    #[test]
    fn connection_closed_is_classified_by_cause_type_and_remaining_connections() {
        let timeout = ConnectionError::<()>::KeepAliveTimeout;
        let io = ConnectionError::<()>::IO(std::io::Error::new(std::io::ErrorKind::ConnectionReset, "reset"));
        let handler = ConnectionError::Handler(());

        assert!(matches!(
            connection_closed_log(Some(&timeout), 1, false),
            ConnectionClosedLog::IdleDuplicate
        ));
        match connection_closed_log(Some(&timeout), 0, false) {
            ConnectionClosedLog::Error(cause) => assert_eq!(format!("{:?}", cause), "KeepAliveTimeout"),
            _ => panic!("the last connection idling out must be a WARN"),
        }
        match connection_closed_log(Some(&io), 1, false) {
            ConnectionClosedLog::Error(cause) => assert!(format!("{:?}", cause).starts_with("IO(")),
            _ => panic!("an IO error must be a WARN"),
        }
        // CRD ch.28 T14 (R27c): a close that timed out is an IO cause too, and carries its text.
        let timed_out = ConnectionError::<()>::IO(std::io::Error::new(std::io::ErrorKind::TimedOut, "close timed out"));
        match connection_closed_log(Some(&timed_out), 1, false) {
            ConnectionClosedLog::Error(cause) => assert!(format!("{:?}", cause).contains("close timed out")),
            _ => panic!("a close that timed out must be a WARN"),
        }
        match connection_closed_log(Some(&handler), 1, false) {
            ConnectionClosedLog::Error(cause) => assert_eq!(format!("{:?}", cause), "Handler(())"),
            _ => panic!("a handler error must be a WARN"),
        }
        assert!(matches!(
            connection_closed_log::<()>(None, 1, false),
            ConnectionClosedLog::Clean
        ));
        assert!(matches!(
            connection_closed_log::<()>(None, 0, false),
            ConnectionClosedLog::Clean
        ));
    }

    /// CRD ch.28 T14 (R27c), the log: a close abandoned at its deadline reaches the swarm event as an IO cause of
    /// kind `TimedOut`, "close timed out" (inside the swarm's wrapper of kind `Other`, as the boxed multiplexer
    /// delivers it). It is a WARN that carries the cause whatever the connections left and the relay input are, so
    /// the log line shows the text and the peer ID of the event.
    #[test]
    fn close_timed_out_is_a_warn_that_carries_the_cause() {
        let timed_out = || std::io::Error::new(std::io::ErrorKind::TimedOut, "close timed out");
        let bare = ConnectionError::<()>::IO(timed_out());
        let boxed = ConnectionError::<()>::IO(std::io::Error::other(timed_out()));

        for cause in [&bare, &boxed] {
            for remaining in [0, 1] {
                for relay_outside_mesh in [false, true] {
                    match connection_closed_log(Some(cause), remaining, relay_outside_mesh) {
                        ConnectionClosedLog::Error(cause) => {
                            let text = format!("{:?}", cause);
                            assert!(text.starts_with("IO("), "{text}");
                            assert!(text.contains("TimedOut"), "{text}");
                            assert!(text.contains("close timed out"), "{text}");
                        },
                        _ => panic!("a close that timed out must be a WARN that carries the cause"),
                    }
                }
            }
        }
    }

    /// CRD ch.28 T13 (R27b), tested on its inputs: the idle close of the last connection to a connected relay
    /// outside the relay mesh is INFO; the same close of a relay-mesh member or of a non-relay peer (the input is
    /// `false` for both) is WARN; an idle close with connections remaining is INFO; every other cause is WARN, and a
    /// close without a cause is a clean INFO close, whatever the relay input says.
    #[test]
    fn idle_close_of_a_relay_outside_the_relay_mesh_is_info() {
        let timeout = ConnectionError::<()>::KeepAliveTimeout;
        let io = ConnectionError::<()>::IO(std::io::Error::new(std::io::ErrorKind::ConnectionReset, "reset"));
        let handler = ConnectionError::Handler(());

        // The last connection to a relay outside the relay mesh.
        assert!(matches!(
            connection_closed_log(Some(&timeout), 0, true),
            ConnectionClosedLog::IdleRelayOutsideMesh
        ));
        // A relay-mesh member or a non-relay peer: the same close stays a WARN.
        match connection_closed_log(Some(&timeout), 0, false) {
            ConnectionClosedLog::Error(cause) => assert_eq!(format!("{:?}", cause), "KeepAliveTimeout"),
            _ => panic!("the last connection of a relay-mesh member or a non-relay peer idling out must be a WARN"),
        }
        // Connections remaining: an INFO idle close, with or without the relay input.
        for relay_outside_mesh in [false, true] {
            assert!(matches!(
                connection_closed_log(Some(&timeout), 1, relay_outside_mesh),
                ConnectionClosedLog::IdleDuplicate
            ));
        }
        // Every other cause is a WARN even for a relay outside the relay mesh, and no cause is a clean close.
        for remaining in [0, 1] {
            match connection_closed_log(Some(&io), remaining, true) {
                ConnectionClosedLog::Error(cause) => assert!(format!("{:?}", cause).starts_with("IO(")),
                _ => panic!("an IO error must be a WARN"),
            }
            match connection_closed_log(Some(&handler), remaining, true) {
                ConnectionClosedLog::Error(cause) => assert_eq!(format!("{:?}", cause), "Handler(())"),
                _ => panic!("a handler error must be a WARN"),
            }
            assert!(matches!(
                connection_closed_log::<()>(None, remaining, true),
                ConnectionClosedLog::Clean
            ));
        }
    }

    /// The remembered keys stay bounded: a full incoming map is cleared.
    #[test]
    fn remembered_keys_stay_bounded() {
        let mut log = ConnectionFailureLog::<u32>::default();
        let start = Instant::now();
        for key in 0..MAX_CONNECTION_FAILURE_LOG_KEYS as u32 {
            assert_eq!(log.level([key], start, Level::Warn), Level::Warn);
        }
        assert_eq!(log.last_high.len(), MAX_CONNECTION_FAILURE_LOG_KEYS);
        assert_eq!(log.level([0], start, Level::Warn), Level::Debug);

        // One more distinct key clears the full map.
        assert_eq!(log.level([u32::MAX], start, Level::Warn), Level::Warn);
        assert_eq!(log.last_high.len(), 1);
        assert_eq!(log.level([0], start, Level::Warn), Level::Warn);

        for key in 1_000..1_000 + 10 * MAX_CONNECTION_FAILURE_LOG_KEYS as u32 {
            log.level([key], start, Level::Warn);
            assert!(log.last_high.len() <= MAX_CONNECTION_FAILURE_LOG_KEYS);
        }
    }

    /// The outgoing map keeps 256 keys and evicts only the one with the oldest failure; the others keep their step.
    #[test]
    fn outgoing_keys_evict_the_oldest() {
        let mut backoff = DialFailureBackoff::default();
        let start = Instant::now();
        let key = |i: u32| DialFailureKey::Address(format!("/ip4/10.0.{}.{}/tcp/1", i / 256, i % 256).parse().unwrap());
        for i in 0..MAX_CONNECTION_FAILURE_LOG_KEYS as u32 {
            let now = start + Duration::from_secs(i as u64);
            assert_eq!(backoff.level(None, vec![key(i)], now).0, Level::Warn);
        }
        // Key 0 gets a later failure, so key 1 is now the oldest.
        let t = start + Duration::from_secs(1000);
        assert_eq!(backoff.level(None, vec![key(0)], t).0, Level::Debug);
        assert_eq!(backoff.level(None, vec![key(9999)], t).0, Level::Warn);
        assert_eq!(backoff.states.len(), MAX_CONNECTION_FAILURE_LOG_KEYS);
        assert!(!backoff.states.contains_key(&key(1)));
        for i in (0..MAX_CONNECTION_FAILURE_LOG_KEYS as u32).filter(|i| *i != 1) {
            assert!(backoff.states.contains_key(&key(i)), "key {} was evicted", i);
        }
        // The kept keys keep their step: key 2 is due 1 h after its first WARN (at 2 s), key 3 (at 3 s) is not yet.
        assert_eq!(
            backoff
                .level(None, vec![key(2)], start + HOUR + Duration::from_secs(2))
                .0,
            Level::Warn
        );
        assert_eq!(
            backoff
                .level(None, vec![key(3)], start + HOUR + Duration::from_secs(2))
                .0,
            Level::Debug
        );
    }
}
