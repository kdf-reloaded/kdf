use super::{noise_error_to_behaviour_error, spawn_gossipsub_with_guards, AdexBehaviourCmd, AdexBehaviourError,
            AdexBehaviourEvent, AdexResponse, NodeType, RelayAddress};
use crate::redial_guard::RedialGuardConfig;
use async_std::task::spawn;
use futures::channel::{mpsc, oneshot};
use futures::future::AbortHandle;
use futures::{Future, SinkExt, StreamExt};
use libp2p::PeerId;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

static TEST_LISTEN_PORT: AtomicU64 = AtomicU64::new(1);

fn next_port() -> u64 { TEST_LISTEN_PORT.fetch_add(1, Ordering::Relaxed) }

fn spawn_boxed(fut: Box<dyn Future<Output = ()> + Send + Unpin + 'static>) { spawn(fut); }

struct Node {
    peer_id: PeerId,
    cmd_tx: mpsc::Sender<AdexBehaviourCmd>,
    abort_handle: AbortHandle,
}

impl Node {
    async fn spawn<F>(port: u64, seednodes: Vec<u64>, on_event: F) -> Node
    where
        F: Fn(mpsc::Sender<AdexBehaviourCmd>, AdexBehaviourEvent) + Send + 'static,
    {
        Node::spawn_with_type(NodeType::RelayInMemory { port }, seednodes, on_event).await
    }

    async fn spawn_light<F>(seednodes: Vec<u64>, on_event: F) -> Node
    where
        F: Fn(mpsc::Sender<AdexBehaviourCmd>, AdexBehaviourEvent) + Send + 'static,
    {
        Node::spawn_with_type(NodeType::LightInMemory, seednodes, on_event).await
    }

    async fn spawn_with_type<F>(node_type: NodeType, seednodes: Vec<u64>, on_event: F) -> Node
    where
        F: Fn(mpsc::Sender<AdexBehaviourCmd>, AdexBehaviourEvent) + Send + 'static,
    {
        Node::spawn_with_guards(node_type, seednodes, RedialGuardConfig::default(), on_event).await
    }

    /// Like `spawn_with_type`, with the redial guard interval and the maintenance tick set by the test
    /// (CRD ch.28 R27a, T12).
    async fn spawn_with_guards<F>(
        node_type: NodeType,
        seednodes: Vec<u64>,
        guard_config: RedialGuardConfig,
        on_event: F,
    ) -> Node
    where
        F: Fn(mpsc::Sender<AdexBehaviourCmd>, AdexBehaviourEvent) + Send + 'static,
    {
        let seednodes = seednodes.into_iter().map(RelayAddress::Memory).collect();
        let (cmd_tx, mut event_rx, peer_id, abort_handle) =
            spawn_gossipsub_with_guards(None, spawn_boxed, seednodes, node_type, |_| {}, guard_config)
                .await
                .expect("Error spawning AdexBehaviour");

        // spawn a response future
        let cmd_tx_fut = cmd_tx.clone();
        spawn(async move {
            loop {
                let cmd_tx_fut = cmd_tx_fut.clone();
                match event_rx.next().await {
                    Some(r) => on_event(cmd_tx_fut, r),
                    _ => {
                        println!("Finish response future");
                        break;
                    },
                }
            }
        });

        Node {
            peer_id,
            cmd_tx,
            abort_handle,
        }
    }

    async fn send_cmd(&mut self, cmd: AdexBehaviourCmd) { self.cmd_tx.send(cmd).await.unwrap(); }

    /// Stops the underlying libp2p swarm driver. The in-memory transport
    /// observes the aborted future as a disconnect on the peer side.
    fn abort(&self) { self.abort_handle.abort(); }

    /// Poll `GetPeersInfo` until the connected peer count reaches exactly
    /// `number`. Panics after `attempts` 500 ms retries.
    async fn wait_peers_exact(&mut self, number: usize, attempts: usize) {
        for _ in 0..attempts {
            let (tx, rx) = oneshot::channel();
            self.cmd_tx
                .send(AdexBehaviourCmd::GetPeersInfo { result_tx: tx })
                .await
                .unwrap();
            let map = rx.await.unwrap();
            if map.len() == number {
                return;
            }
            async_std::task::sleep(Duration::from_millis(500)).await;
        }
        panic!("wait_peers_exact({number}) attempts exceeded");
    }

    async fn wait_peers(&mut self, number: usize) {
        let mut attempts = 0;
        loop {
            let (tx, rx) = oneshot::channel();
            self.cmd_tx
                .send(AdexBehaviourCmd::GetPeersInfo { result_tx: tx })
                .await
                .unwrap();
            match rx.await {
                Ok(map) => {
                    if map.len() >= number {
                        return;
                    }
                    async_std::task::sleep(Duration::from_millis(500)).await;
                },
                Err(e) => panic!("{}", e),
            }
            attempts += 1;
            if attempts >= 10 {
                panic!("wait_peers {} attempts exceeded", attempts);
            }
        }
    }
}

#[tokio::test]
async fn test_request_response_ok() {
    let _ = env_logger::try_init();

    let request_received = Arc::new(AtomicBool::new(false));
    let request_received_cpy = request_received.clone();

    let node1_port = next_port();
    let node1 = Node::spawn(node1_port, vec![], move |mut cmd_tx, event| {
        let (request, response_channel) = match event {
            AdexBehaviourEvent::PeerRequest {
                request,
                response_channel,
                ..
            } => (request, response_channel),
            _ => return,
        };

        request_received_cpy.store(true, Ordering::Relaxed);
        assert_eq!(request, b"test request");

        let res = AdexResponse::Ok {
            response: b"test response".to_vec(),
        };
        cmd_tx
            .try_send(AdexBehaviourCmd::SendResponse { res, response_channel })
            .unwrap();
    })
    .await;

    let mut node2 = Node::spawn(next_port(), vec![node1_port], |_, _| ()).await;

    node2.wait_peers(1).await;

    let (response_tx, response_rx) = oneshot::channel();
    node2
        .send_cmd(AdexBehaviourCmd::RequestAnyRelay {
            req: b"test request".to_vec(),
            response_tx,
        })
        .await;

    let response = response_rx.await.unwrap();
    assert_eq!(response, Some((node1.peer_id, b"test response".to_vec())));

    assert!(request_received.load(Ordering::Relaxed));
}

#[tokio::test]
async fn test_request_response_ok_three_peers() {
    let _ = env_logger::try_init();

    #[derive(Default)]
    struct RequestHandler {
        requests: u8,
    }

    impl RequestHandler {
        fn handle(&mut self, mut cmd_tx: mpsc::Sender<AdexBehaviourCmd>, event: AdexBehaviourEvent) {
            let (request, response_channel) = match event {
                AdexBehaviourEvent::PeerRequest {
                    request,
                    response_channel,
                    ..
                } => (request, response_channel),
                _ => return,
            };

            self.requests += 1;

            assert_eq!(request, b"test request");

            // the first time we should respond the none
            if self.requests == 1 {
                let res = AdexResponse::None;
                cmd_tx
                    .try_send(AdexBehaviourCmd::SendResponse { res, response_channel })
                    .unwrap();
                return;
            }

            // the second time we should respond an error
            if self.requests == 2 {
                let res = AdexResponse::Err {
                    error: "test error".into(),
                };
                cmd_tx
                    .try_send(AdexBehaviourCmd::SendResponse { res, response_channel })
                    .unwrap();
                return;
            }

            // the third time we should respond an ok
            if self.requests == 3 {
                let res = AdexResponse::Ok {
                    response: format!("success {} request", self.requests).as_bytes().to_vec(),
                };
                cmd_tx
                    .try_send(AdexBehaviourCmd::SendResponse { res, response_channel })
                    .unwrap();
                return;
            }

            panic!("Request received more than 3 times");
        }
    }

    let request_handler = Arc::new(Mutex::new(RequestHandler::default()));

    let mut receivers = Vec::new();
    for _ in 0..3 {
        let handler = request_handler.clone();
        let receiver_port = next_port();
        let receiver = Node::spawn(receiver_port, vec![], move |cmd_tx, event| {
            let mut handler = handler.lock().unwrap();
            handler.handle(cmd_tx, event)
        })
        .await;
        receivers.push((receiver_port, receiver));
    }

    let mut sender = Node::spawn(
        next_port(),
        receivers.iter().map(|(port, _)| *port).collect(),
        |_, _| (),
    )
    .await;

    sender.wait_peers(3).await;

    let (response_tx, response_rx) = oneshot::channel();
    sender
        .send_cmd(AdexBehaviourCmd::RequestAnyRelay {
            req: b"test request".to_vec(),
            response_tx,
        })
        .await;

    let (_peer_id, res) = response_rx.await.unwrap().unwrap();
    assert_eq!(res, b"success 3 request".to_vec());
}

#[tokio::test]
async fn test_request_response_none() {
    let _ = env_logger::try_init();

    let request_received = Arc::new(AtomicBool::new(false));
    let request_received_cpy = request_received.clone();

    let node1_port = next_port();
    let _node1 = Node::spawn(node1_port, vec![], move |mut cmd_tx, event| {
        let (request, response_channel) = match event {
            AdexBehaviourEvent::PeerRequest {
                request,
                response_channel,
                ..
            } => (request, response_channel),
            _ => return,
        };

        request_received_cpy.store(true, Ordering::Relaxed);
        assert_eq!(request, b"test request");

        let res = AdexResponse::None;
        cmd_tx
            .try_send(AdexBehaviourCmd::SendResponse { res, response_channel })
            .unwrap();
    })
    .await;

    let mut node2 = Node::spawn(next_port(), vec![node1_port], |_, _| ()).await;

    node2.wait_peers(1).await;

    let (response_tx, response_rx) = oneshot::channel();
    node2
        .send_cmd(AdexBehaviourCmd::RequestAnyRelay {
            req: b"test request".to_vec(),
            response_tx,
        })
        .await;

    assert_eq!(response_rx.await.unwrap(), None);
    assert!(request_received.load(Ordering::Relaxed));
}

#[tokio::test]
async fn test_request_peers_ok_three_peers() {
    let _ = env_logger::try_init();

    let receiver1_port = next_port();
    let receiver1 = Node::spawn(receiver1_port, vec![], move |mut cmd_tx, event| {
        let (request, response_channel) = match event {
            AdexBehaviourEvent::PeerRequest {
                request,
                response_channel,
                ..
            } => (request, response_channel),
            _ => return,
        };

        assert_eq!(request, b"test request");

        let res = AdexResponse::None;
        cmd_tx
            .try_send(AdexBehaviourCmd::SendResponse { res, response_channel })
            .unwrap();
    })
    .await;

    let receiver2_port = next_port();
    let receiver2 = Node::spawn(receiver2_port, vec![], move |mut cmd_tx, event| {
        let (request, response_channel) = match event {
            AdexBehaviourEvent::PeerRequest {
                request,
                response_channel,
                ..
            } => (request, response_channel),
            _ => return,
        };

        assert_eq!(request, b"test request");

        let res = AdexResponse::Err {
            error: "test error".into(),
        };
        cmd_tx
            .try_send(AdexBehaviourCmd::SendResponse { res, response_channel })
            .unwrap();
    })
    .await;

    let receiver3_port = next_port();
    let receiver3 = Node::spawn(receiver3_port, vec![], move |mut cmd_tx, event| {
        let (request, response_channel) = match event {
            AdexBehaviourEvent::PeerRequest {
                request,
                response_channel,
                ..
            } => (request, response_channel),
            _ => return,
        };

        assert_eq!(request, b"test request");

        let res = AdexResponse::Ok {
            response: b"test response".to_vec(),
        };
        cmd_tx
            .try_send(AdexBehaviourCmd::SendResponse { res, response_channel })
            .unwrap();
    })
    .await;
    let mut sender = Node::spawn(
        next_port(),
        vec![receiver1_port, receiver2_port, receiver3_port],
        |_, _| (),
    )
    .await;

    sender.wait_peers(3).await;

    let (response_tx, response_rx) = oneshot::channel();
    sender
        .send_cmd(AdexBehaviourCmd::RequestRelays {
            req: b"test request".to_vec(),
            response_tx,
        })
        .await;

    let mut expected = vec![
        (receiver1.peer_id, AdexResponse::None),
        (receiver2.peer_id, AdexResponse::Err {
            error: "test error".into(),
        }),
        (receiver3.peer_id, AdexResponse::Ok {
            response: b"test response".to_vec(),
        }),
    ];
    expected.sort_by_key(|x| x.0);

    let mut responses = response_rx.await.unwrap();
    responses.sort_by_key(|x| x.0);
    assert_eq!(responses, expected);
}

// ── TP3: P2P / Gossipsub Smoke Tests ────────────────────────────────────
//
// These tests exercise the full publish/subscribe path of the
// `AtomicDexBehaviour` over the in-memory libp2p transport. They are
// pure-Rust replacements for the multi-process smoke tests originally
// scoped under TP3, covering the same propagation invariants without
// spawning external KDF binaries.
//
// In this fork relay nodes (`i_am_relay = true`) treat themselves as
// implicitly subscribed to every topic and the local `subscribe()` call
// becomes a no-op. To exercise real SUBSCRIBE / publish propagation we
// therefore use light clients (`NodeType::LightInMemory`) seeded to a
// relay backbone.

/// A light client subscribing to a topic must surface as a `Subscribed`
/// event on the connected relay (the relay is the one that receives the
/// remote SUBSCRIBE control message).
#[tokio::test]
async fn test_subscribe_propagates_to_remote_peer() {
    let _ = env_logger::try_init();

    let topic = "tp3-smoke-subscribe".to_owned();

    let relay_subs: Arc<Mutex<Vec<libp2p::gossipsub::TopicHash>>> = Arc::new(Mutex::new(Vec::new()));
    let relay_subs_cpy = relay_subs.clone();

    let relay_port = next_port();
    let mut relay = Node::spawn(relay_port, vec![], move |_cmd_tx, event| {
        if let AdexBehaviourEvent::Subscribed { topic, .. } = event {
            relay_subs_cpy.lock().unwrap().push(topic);
        }
    })
    .await;

    let mut subscriber = Node::spawn_light(vec![relay_port], |_, _| ()).await;
    subscriber.wait_peers(1).await;

    subscriber
        .send_cmd(AdexBehaviourCmd::Subscribe { topic: topic.clone() })
        .await;

    let mut got = false;
    for _ in 0..30 {
        if relay_subs.lock().unwrap().iter().any(|t| t.as_str() == topic) {
            got = true;
            break;
        }
        async_std::task::sleep(Duration::from_millis(500)).await;
    }
    let observed = relay_subs.lock().unwrap().clone();
    assert!(got, "relay never observed Subscribed event for {topic}: {observed:?}",);

    let _ = &mut relay;
}

/// A light client that leaves a topic it subscribed to (`AdexBehaviourCmd::Unsubscribe`) must surface as an
/// `Unsubscribed` event on the connected relay. The version-two swap leaves its per-swap topic this way when its
/// run ends (CRD ch.52 R5, R59).
#[tokio::test]
async fn test_unsubscribe_propagates_to_remote_peer() {
    let _ = env_logger::try_init();

    let topic = "tp3-smoke-unsubscribe".to_owned();

    let relay_subs: Arc<Mutex<Vec<libp2p::gossipsub::TopicHash>>> = Arc::new(Mutex::new(Vec::new()));
    let relay_unsubs: Arc<Mutex<Vec<libp2p::gossipsub::TopicHash>>> = Arc::new(Mutex::new(Vec::new()));
    let (relay_subs_cpy, relay_unsubs_cpy) = (relay_subs.clone(), relay_unsubs.clone());

    let relay_port = next_port();
    let mut relay = Node::spawn(relay_port, vec![], move |_cmd_tx, event| match event {
        AdexBehaviourEvent::Subscribed { topic, .. } => relay_subs_cpy.lock().unwrap().push(topic),
        AdexBehaviourEvent::Unsubscribed { topic, .. } => relay_unsubs_cpy.lock().unwrap().push(topic),
        _ => (),
    })
    .await;

    let mut subscriber = Node::spawn_light(vec![relay_port], |_, _| ()).await;
    subscriber.wait_peers(1).await;

    subscriber
        .send_cmd(AdexBehaviourCmd::Subscribe { topic: topic.clone() })
        .await;
    for _ in 0..30 {
        if relay_subs.lock().unwrap().iter().any(|t| t.as_str() == topic) {
            break;
        }
        async_std::task::sleep(Duration::from_millis(500)).await;
    }
    subscriber
        .send_cmd(AdexBehaviourCmd::Unsubscribe { topic: topic.clone() })
        .await;

    let mut got = false;
    for _ in 0..30 {
        if relay_unsubs.lock().unwrap().iter().any(|t| t.as_str() == topic) {
            got = true;
            break;
        }
        async_std::task::sleep(Duration::from_millis(500)).await;
    }
    let observed = relay_unsubs.lock().unwrap().clone();
    assert!(got, "relay never observed Unsubscribed event for {topic}: {observed:?}",);

    let _ = &mut relay;
}

/// Light publisher → relay → light subscriber. The subscriber must
/// receive a `Message` event for the payload broadcast by the publisher
/// after both lights have joined the topic mesh through the relay.
#[tokio::test]
async fn test_publish_reaches_direct_subscriber() {
    let _ = env_logger::try_init();

    let topic = "tp3-smoke-publish-direct".to_owned();
    let payload = b"hello from publisher".to_vec();

    let received: Arc<Mutex<Vec<Vec<u8>>>> = Arc::new(Mutex::new(Vec::new()));
    let received_cpy = received.clone();

    let relay_port = next_port();
    let mut _relay = Node::spawn(relay_port, vec![], |mut cmd_tx, event| {
        if let AdexBehaviourEvent::Message(peer_id, message_id, _) = event {
            let _ = cmd_tx.try_send(AdexBehaviourCmd::PropagateMessage {
                message_id,
                propagation_source: peer_id,
                priority: false,
            });
        }
    })
    .await;

    let mut publisher = Node::spawn_light(vec![relay_port], |_, _| ()).await;
    let mut subscriber = Node::spawn_light(vec![relay_port], move |_cmd_tx, event| {
        if let AdexBehaviourEvent::Message(_, _, msg) = event {
            received_cpy.lock().unwrap().push(msg.data);
        }
    })
    .await;

    publisher.wait_peers(1).await;
    subscriber.wait_peers(1).await;

    publisher
        .send_cmd(AdexBehaviourCmd::Subscribe { topic: topic.clone() })
        .await;
    subscriber
        .send_cmd(AdexBehaviourCmd::Subscribe { topic: topic.clone() })
        .await;

    // Allow gossipsub heartbeats (initial delay 5 s, interval 1 s) to
    // exchange SUBSCRIBE control messages and form the relay mesh that
    // carries published payloads from the light publisher to the relay.
    async_std::task::sleep(Duration::from_secs(15)).await;

    publisher
        .send_cmd(AdexBehaviourCmd::PublishMsg {
            topics: vec![topic.clone()],
            msg: payload.clone(),
            priority: false,
        })
        .await;

    for _ in 0..30 {
        if !received.lock().unwrap().is_empty() {
            break;
        }
        async_std::task::sleep(Duration::from_millis(500)).await;
    }

    let observed = received.lock().unwrap().clone();
    assert!(
        observed.contains(&payload),
        "subscriber never received published payload: {observed:?}",
    );
}

/// Light publisher → relay1 → relay2 → light subscriber. The subscriber
/// is two hops away from the publisher, so the message must traverse the
/// relay-to-relay mesh to reach it.
#[tokio::test]
async fn test_publish_reaches_subscriber_via_relay() {
    let _ = env_logger::try_init();

    let topic = "tp3-smoke-publish-relay".to_owned();
    let payload = b"hello from publisher via relay".to_vec();

    let received: Arc<Mutex<Vec<Vec<u8>>>> = Arc::new(Mutex::new(Vec::new()));
    let received_cpy = received.clone();

    let relay1_port = next_port();
    let mut _relay1 = Node::spawn(relay1_port, vec![], |mut cmd_tx, event| {
        if let AdexBehaviourEvent::Message(peer_id, message_id, _) = event {
            let _ = cmd_tx.try_send(AdexBehaviourCmd::PropagateMessage {
                message_id,
                propagation_source: peer_id,
                priority: false,
            });
        }
    })
    .await;

    let relay2_port = next_port();
    let mut relay2 = Node::spawn(relay2_port, vec![relay1_port], |mut cmd_tx, event| {
        if let AdexBehaviourEvent::Message(peer_id, message_id, _) = event {
            let _ = cmd_tx.try_send(AdexBehaviourCmd::PropagateMessage {
                message_id,
                propagation_source: peer_id,
                priority: false,
            });
        }
    })
    .await;
    relay2.wait_peers(1).await;

    let mut publisher = Node::spawn_light(vec![relay1_port], |_, _| ()).await;
    let mut subscriber = Node::spawn_light(vec![relay2_port], move |_cmd_tx, event| {
        if let AdexBehaviourEvent::Message(_, _, msg) = event {
            received_cpy.lock().unwrap().push(msg.data);
        }
    })
    .await;

    publisher.wait_peers(1).await;
    subscriber.wait_peers(1).await;

    publisher
        .send_cmd(AdexBehaviourCmd::Subscribe { topic: topic.clone() })
        .await;
    subscriber
        .send_cmd(AdexBehaviourCmd::Subscribe { topic: topic.clone() })
        .await;

    async_std::task::sleep(Duration::from_secs(20)).await;

    publisher
        .send_cmd(AdexBehaviourCmd::PublishMsg {
            topics: vec![topic.clone()],
            msg: payload.clone(),
            priority: false,
        })
        .await;

    for _ in 0..40 {
        if !received.lock().unwrap().is_empty() {
            break;
        }
        async_std::task::sleep(Duration::from_millis(500)).await;
    }

    let observed = received.lock().unwrap().clone();
    assert!(
        observed.contains(&payload),
        "relayed subscriber never received payload: {observed:?}",
    );
}

/// Disconnection edge case: when a relay's swarm driver is aborted the
/// light clients connected to it must observe the peer drop. Exercises
/// the libp2p-level teardown path (in-memory channel close propagating
/// to `inject_disconnected` on the remote side).
#[tokio::test]
async fn test_light_client_observes_relay_disconnect() {
    let _ = env_logger::try_init();

    let relay_port = next_port();
    let relay = Node::spawn(relay_port, vec![], |_, _| ()).await;

    let mut light_a = Node::spawn_light(vec![relay_port], |_, _| ()).await;
    let mut light_b = Node::spawn_light(vec![relay_port], |_, _| ()).await;

    light_a.wait_peers(1).await;
    light_b.wait_peers(1).await;

    // Tear down the relay swarm. Both light clients should drop their
    // only peer within a few poll iterations.
    relay.abort();

    light_a.wait_peers_exact(0, 30).await;
    light_b.wait_peers_exact(0, 30).await;
}

/// Watcher-node smoke test: a third light client passively subscribed to
/// the same topic as the swap participants must receive every published
/// message. Models the real-world watcher node that monitors
/// counterparty swap traffic without participating in the swap itself.
///
/// Topology: publisher (light) → relay → { participant (light), watcher (light) }
/// Both subscribers must observe the same payloads in order.
#[tokio::test]
async fn test_watcher_node_observes_swap_traffic() {
    let _ = env_logger::try_init();

    let topic = "tp3-smoke-watcher".to_owned();
    let payload_a = b"swap-msg-1".to_vec();
    let payload_b = b"swap-msg-2".to_vec();

    let participant_rx: Arc<Mutex<Vec<Vec<u8>>>> = Arc::new(Mutex::new(Vec::new()));
    let participant_rx_cpy = participant_rx.clone();

    let watcher_rx: Arc<Mutex<Vec<Vec<u8>>>> = Arc::new(Mutex::new(Vec::new()));
    let watcher_rx_cpy = watcher_rx.clone();

    let relay_port = next_port();
    let mut relay = Node::spawn(relay_port, vec![], |mut cmd_tx, event| {
        if let AdexBehaviourEvent::Message(peer_id, message_id, _) = event {
            let _ = cmd_tx.try_send(AdexBehaviourCmd::PropagateMessage {
                message_id,
                propagation_source: peer_id,
                priority: false,
            });
        }
    })
    .await;

    let mut publisher = Node::spawn_light(vec![relay_port], |_, _| ()).await;
    let mut participant = Node::spawn_light(vec![relay_port], move |_cmd_tx, event| {
        if let AdexBehaviourEvent::Message(_, _, msg) = event {
            participant_rx_cpy.lock().unwrap().push(msg.data);
        }
    })
    .await;
    let mut watcher = Node::spawn_light(vec![relay_port], move |_cmd_tx, event| {
        if let AdexBehaviourEvent::Message(_, _, msg) = event {
            watcher_rx_cpy.lock().unwrap().push(msg.data);
        }
    })
    .await;

    relay.wait_peers(3).await;
    publisher.wait_peers(1).await;
    participant.wait_peers(1).await;
    watcher.wait_peers(1).await;

    publisher
        .send_cmd(AdexBehaviourCmd::Subscribe { topic: topic.clone() })
        .await;
    participant
        .send_cmd(AdexBehaviourCmd::Subscribe { topic: topic.clone() })
        .await;
    watcher
        .send_cmd(AdexBehaviourCmd::Subscribe { topic: topic.clone() })
        .await;

    // Allow the gossipsub mesh to converge across all three subscribers.
    async_std::task::sleep(Duration::from_secs(20)).await;

    publisher
        .send_cmd(AdexBehaviourCmd::PublishMsg {
            topics: vec![topic.clone()],
            msg: payload_a.clone(),
            priority: false,
        })
        .await;
    publisher
        .send_cmd(AdexBehaviourCmd::PublishMsg {
            topics: vec![topic.clone()],
            msg: payload_b.clone(),
            priority: false,
        })
        .await;

    for _ in 0..40 {
        let p_done = participant_rx.lock().unwrap().len() >= 2;
        let w_done = watcher_rx.lock().unwrap().len() >= 2;
        if p_done && w_done {
            break;
        }
        async_std::task::sleep(Duration::from_millis(500)).await;
    }

    let p_observed = participant_rx.lock().unwrap().clone();
    let w_observed = watcher_rx.lock().unwrap().clone();

    assert!(
        p_observed.contains(&payload_a) && p_observed.contains(&payload_b),
        "swap participant missed payloads: {p_observed:?}",
    );
    assert!(
        w_observed.contains(&payload_a) && w_observed.contains(&payload_b),
        "watcher node missed payloads: {w_observed:?}",
    );
}

mod message_id_encoding {
    use super::super::gossipsub_message_id;
    use std::collections::hash_map::DefaultHasher;
    use std::hash::{Hash, Hasher};

    const PAYLOAD: &[u8] = b"kdf-reloaded message id fixture";
    const SEQNO: Option<u64> = Some(0x0102_0304_0506_0708);

    /// Independent computation of the R13 hash: payload bytes, then sequence number.
    fn reference_hash(data: &[u8], seqno: Option<u64>) -> u64 {
        let mut h = DefaultHasher::new();
        data.to_vec().hash(&mut h);
        seqno.hash(&mut h);
        h.finish()
    }

    #[test]
    fn message_id_is_eight_bytes_big_endian_of_hash() {
        let id = gossipsub_message_id(PAYLOAD, SEQNO);
        assert_eq!(id.0.len(), 8);
        assert_eq!(id.0, reference_hash(PAYLOAD, SEQNO).to_be_bytes().to_vec());
        // Pinned literal: catches a change of hasher, field order or byte order.
        assert_eq!(id.0, vec![69u8, 145, 39, 43, 92, 48, 22, 110]);
    }

    #[test]
    fn message_id_is_not_decimal_ascii() {
        let id = gossipsub_message_id(PAYLOAD, SEQNO);
        let decimal = reference_hash(PAYLOAD, SEQNO).to_string();
        assert_ne!(id.0, decimal.as_bytes());
        assert_eq!(id.0.len(), 8);
        assert!(decimal.len() <= 20);
    }

    #[test]
    fn message_id_is_content_addressed() {
        let a = gossipsub_message_id(PAYLOAD, Some(1));
        let b = gossipsub_message_id(PAYLOAD, Some(2));
        assert_ne!(a, b);
        assert_ne!(a, gossipsub_message_id(PAYLOAD, None));
        assert_eq!(a, gossipsub_message_id(PAYLOAD, Some(1)));
        assert_ne!(a, gossipsub_message_id(b"other payload", Some(1)));
    }
}

/// Spawns a light node that dials the given relay ports and counts the `RelayMeshJoined` events it gets.
async fn light_node_counting_relay_mesh_joins(relay_ports: Vec<u64>) -> (Node, Arc<std::sync::atomic::AtomicUsize>) {
    let joins = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let joins_cpy = joins.clone();
    let light = Node::spawn_light(relay_ports, move |_cmd_tx, event| {
        if let AdexBehaviourEvent::RelayMeshJoined { .. } = event {
            joins_cpy.fetch_add(1, Ordering::Relaxed);
        }
    })
    .await;
    (light, joins)
}

async fn wait_for_joins(joins: &Arc<std::sync::atomic::AtomicUsize>, want: usize, secs: u64) {
    for _ in 0..secs * 2 {
        if joins.load(Ordering::Relaxed) >= want {
            return;
        }
        async_std::task::sleep(Duration::from_millis(500)).await;
    }
    panic!(
        "expected {want} relay mesh join event(s), got {}",
        joins.load(Ordering::Relaxed)
    );
}

/// CRD ch.32 §32.9B R-MP4: a light node learns that a relay it is connected to joined its relay mesh, once.
#[tokio::test]
async fn test_relay_mesh_join_is_reported_once_after_connecting() {
    let _ = env_logger::try_init();
    let relay_port = next_port();
    let _relay = Node::spawn(relay_port, vec![], |_, _| ()).await;
    let (_light, joins) = light_node_counting_relay_mesh_joins(vec![relay_port]).await;
    wait_for_joins(&joins, 1, 20).await;
    // Nothing more is reported for the same relay.
    async_std::task::sleep(Duration::from_secs(3)).await;
    assert_eq!(joins.load(Ordering::Relaxed), 1);
}

/// CRD ch.32 §32.9B R-MP4, T-MP7 (transport part): after the relay's connection is closed and the node
/// connects to a relay again, the join of the relay mesh is reported again. The light node redials its bootstrap
/// addresses at its next relay maintenance tick, every 30 seconds.
#[tokio::test]
#[ignore = "waits for the 30 s relay maintenance tick of the light node"]
async fn test_relay_mesh_join_is_reported_again_after_a_forced_close() {
    let _ = env_logger::try_init();
    let (first_port, second_port) = (next_port(), next_port());
    let first = Node::spawn(first_port, vec![], |_, _| ()).await;
    let (mut light, joins) = light_node_counting_relay_mesh_joins(vec![first_port, second_port]).await;
    wait_for_joins(&joins, 1, 20).await;

    first.abort();
    light.wait_peers_exact(0, 40).await;
    let _second = Node::spawn(second_port, vec![], |_, _| ()).await;
    wait_for_joins(&joins, 2, 90).await;
}

/// CRD ch.32 R-Q5d item 2: the relays a node is connected to are listed by `GetConnectedRelays`.
#[tokio::test]
async fn test_connected_relays_lists_the_relay_a_light_node_is_connected_to() {
    let _ = env_logger::try_init();
    let relay_port = next_port();
    let relay = Node::spawn(relay_port, vec![], |_, _| ()).await;
    let mut light = Node::spawn_light(vec![relay_port], |_, _| ()).await;
    light.wait_peers(1).await;

    let wanted = vec![relay.peer_id.to_string()];
    for _ in 0..20 {
        if super::get_connected_relays(light.cmd_tx.clone()).await == wanted {
            return;
        }
        async_std::task::sleep(Duration::from_millis(500)).await;
    }
    panic!(
        "the connected relay was not listed: {:?}",
        super::get_connected_relays(light.cmd_tx.clone()).await
    );
}

/// CRD ch.32 R-Q5d item 1: a command that cannot be sent, or whose reply channel is dropped, is "no relay".
#[tokio::test]
async fn test_connected_relays_is_empty_when_the_command_cannot_be_answered() {
    let (tx, rx) = mpsc::channel(1);
    drop(rx);
    assert!(super::get_connected_relays(tx).await.is_empty());

    let (tx, mut rx) = mpsc::channel(1);
    let (relays, _) = futures::join!(super::get_connected_relays(tx), async {
        match rx.next().await {
            Some(AdexBehaviourCmd::GetConnectedRelays { result_tx }) => drop(result_tx),
            other => panic!("unexpected command {:?}", other),
        }
    });
    assert!(relays.is_empty());
}

/// The number of connections a node holds, summed over its peers.
async fn connection_count(node: &mut Node) -> usize {
    let (tx, rx) = oneshot::channel();
    node.send_cmd(AdexBehaviourCmd::GetPeersInfo { result_tx: tx }).await;
    rx.await.unwrap().values().map(Vec::len).sum()
}

/// CRD ch.28 R27a item 1, T12: a bootstrap address dialed at start-up is not dialed again before the guard interval
/// has passed, even though the dial failed and the seed has come up since. It is dialed at the first tick after the
/// interval.
#[tokio::test]
async fn test_failed_startup_dial_is_not_repeated_before_the_guard_interval() {
    let _ = env_logger::try_init();
    let config = RedialGuardConfig {
        interval: Duration::from_secs(3),
        tick: Duration::from_millis(200),
        ..RedialGuardConfig::default()
    };
    let seed_port = next_port();

    let started = std::time::Instant::now();
    // The seed is not up yet, so the start-up dial fails.
    let mut light = Node::spawn_with_guards(NodeType::LightInMemory, vec![seed_port], config, |_, _| ()).await;
    async_std::task::sleep(Duration::from_millis(300)).await;
    let _seed = Node::spawn(seed_port, vec![], |_, _| ()).await;

    // Five ticks pass with the seed listening: without the guard the node would have dialed it at the first one.
    async_std::task::sleep(Duration::from_millis(1_200)).await;
    assert_eq!(connection_count(&mut light).await, 0, "the guarded address was dialed");

    // The first tick after the interval dials it.
    light.wait_peers_exact(1, 20).await;
    assert!(
        started.elapsed() >= config.interval,
        "connected after {:?}, before the guard interval {:?}",
        started.elapsed(),
        config.interval
    );
}

/// CRD ch.28 R27a, T12: a node below its low watermark that is connected to a seed opens no further connection to
/// it over 10 ticks. The guard interval is longer than the connection handshake but passes several times during the
/// run, so that the connection checks of RQ1a item 6 and R27a item 2 keep the node away, not only the guard.
#[tokio::test]
async fn test_connected_seed_gets_no_second_connection_over_ten_ticks() {
    let _ = env_logger::try_init();
    let config = RedialGuardConfig {
        interval: Duration::from_millis(400),
        tick: Duration::from_millis(100),
        ..RedialGuardConfig::default()
    };
    let (seed_port, node_port) = (next_port(), next_port());
    let _seed = Node::spawn_with_guards(NodeType::RelayInMemory { port: seed_port }, vec![], config, |_, _| ()).await;
    // A relay needs four relays to reach its low watermark, so it stays below it with the one seed.
    let mut node = Node::spawn_with_guards(
        NodeType::RelayInMemory { port: node_port },
        vec![seed_port],
        config,
        |_, _| (),
    )
    .await;

    node.wait_peers_exact(1, 20).await;
    assert_eq!(connection_count(&mut node).await, 1);
    for tick in 0..10 {
        async_std::task::sleep(config.tick).await;
        assert_eq!(connection_count(&mut node).await, 1, "tick {}", tick);
    }
}

#[test]
fn noise_setup_failure_maps_to_typed_start_up_error() {
    let err = noise_error_to_behaviour_error(libp2p::noise::Error::Io(std::io::Error::other("key failure")));
    assert!(matches!(err, AdexBehaviourError::NoiseConfig(_)));
    assert!(err
        .to_string()
        .starts_with("Failed to set up the encrypted P2P transport"));
}
