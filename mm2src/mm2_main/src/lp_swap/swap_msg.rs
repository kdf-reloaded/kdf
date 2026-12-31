use super::*;

#[derive(Clone, Debug, Deserialize, Serialize)]
pub enum SwapMsg {
    Negotiation(NegotiationDataMsg),
    NegotiationReply(NegotiationDataMsg),
    Negotiated(bool),
    TakerFee(Vec<u8>),
    MakerPayment(Vec<u8>),
    TakerPayment(Vec<u8>),
}

#[derive(Debug, Default)]
pub struct SwapMsgStore {
    pub(crate) negotiation: Option<NegotiationDataMsg>,
    pub(crate) negotiation_reply: Option<NegotiationDataMsg>,
    pub(crate) negotiated: Option<bool>,
    pub(crate) taker_fee: Option<Vec<u8>>,
    pub(crate) maker_payment: Option<Vec<u8>>,
    pub(crate) taker_payment: Option<Vec<u8>>,
    pub(crate) accept_only_from: bits256,
}

impl SwapMsgStore {
    pub fn new(accept_only_from: bits256) -> Self {
        SwapMsgStore {
            accept_only_from,
            ..Default::default()
        }
    }
}

/// The key a V1 swap message is signed with and the peer it is sent from: the swap's per-swap `p2p_privkey`
/// (from that key's own peer), or else the swap's own node key pair (CRD ch.05 R45 item 3, R47), sent from this
/// node.
pub(super) fn signing_identity(
    p2p_privkey: &Option<KeyPair>,
    node_key_pair: &KeyPair,
) -> ([u8; 32], Option<mm2_p2p::PeerId>) {
    match p2p_privkey {
        Some(keypair) => (keypair.private_bytes(), Some(keypair.libp2p_peer_id())),
        None => (node_key_pair.private().secret.take(), None),
    }
}

/// The AbortHandle that aborts on drop
pub struct AbortOnDropHandle(AbortHandle);

impl Drop for AbortOnDropHandle {
    fn drop(&mut self) { self.0.abort(); }
}

/// Spawns the loop that broadcasts message every `interval` seconds returning the AbortOnDropHandle
/// to stop it. `node_key_pair` is the swap's own node key (CRD ch.05 R47), which signs the message when the swap
/// has no per-swap `p2p_privkey`.
pub fn broadcast_swap_message_every(
    ctx: MmArc,
    topic: String,
    msg: SwapMsg,
    interval: f64,
    p2p_privkey: Option<KeyPair>,
    node_key_pair: KeyPair,
) -> AbortOnDropHandle {
    let fut = async move {
        loop {
            broadcast_swap_message(&ctx, topic.clone(), msg.clone(), &p2p_privkey, &node_key_pair);
            Timer::sleep(interval).await;
        }
    };
    let (abortable, abort_handle) = abortable(fut);
    spawn(abortable.unwrap_or_else(|_| ()));
    AbortOnDropHandle(abort_handle)
}

/// Broadcast the swap message once, signed with `p2p_privkey` or else with the swap's `node_key_pair`
pub fn broadcast_swap_message(
    ctx: &MmArc,
    topic: String,
    msg: SwapMsg,
    p2p_privkey: &Option<KeyPair>,
    node_key_pair: &KeyPair,
) {
    let (p2p_private, from) = signing_identity(p2p_privkey, node_key_pair);
    let encoded_msg = encode_and_sign(&msg, &p2p_private).unwrap();
    broadcast_p2p_msg(ctx, vec![topic], encoded_msg, from);
}

/// Broadcast the tx message once, signed with `p2p_privkey` or else with the swap's `node_key_pair`
pub fn broadcast_p2p_tx_msg(
    ctx: &MmArc,
    topic: String,
    msg: &TransactionEnum,
    p2p_privkey: &Option<KeyPair>,
    node_key_pair: &KeyPair,
) {
    let (p2p_private, from) = signing_identity(p2p_privkey, node_key_pair);

    let encoded_msg = encode_and_sign(&msg.tx_hex(), &p2p_private).unwrap();
    broadcast_p2p_msg(ctx, vec![topic], encoded_msg, from);
}

/// Encodes `msg`, signs it with `signer` and broadcasts it once on `topic`, sent from the peer identity derived from
/// `signer`. The taker's watcher payload is signed with its taker-coin HTLC key this way (CRD ch.09 §9.10A item 6.1),
/// so that the watcher reads that key as the publishing key.
pub fn broadcast_msg_signed_by<T: Serialize>(ctx: &MmArc, topic: String, msg: &T, signer: &KeyPair) {
    if let Ok(encoded) = encode_and_sign(msg, &signer.private_bytes()) {
        broadcast_p2p_msg(ctx, vec![topic], encoded, Some(signer.libp2p_peer_id()));
    }
}

/// Spawns the loop that broadcasts `msg` signed by `signer` ([`broadcast_msg_signed_by`]) every `interval` seconds, the
/// first time after one interval. Returns the handle that stops it on drop.
pub fn broadcast_msg_signed_by_every<T: 'static + Serialize + Send>(
    ctx: MmArc,
    topic: String,
    msg: T,
    interval: f64,
    signer: KeyPair,
) -> AbortOnDropHandle {
    let fut = async move {
        loop {
            Timer::sleep(interval).await;
            broadcast_msg_signed_by(&ctx, topic.clone(), &msg, &signer);
        }
    };
    let (abortable, abort_handle) = abortable(fut);
    spawn(abortable.unwrap_or_else(|_| ()));
    AbortOnDropHandle(abort_handle)
}

pub async fn process_msg(ctx: MmArc, topic: &str, msg: &[u8]) {
    let uuid = match Uuid::from_str(topic) {
        Ok(u) => u,
        Err(_) => return,
    };
    let msg = match decode_signed::<SwapMsg>(msg) {
        Ok(m) => m,
        Err(swap_msg_err) => {
            #[cfg(not(target_arch = "wasm32"))]
            match json::from_slice::<SwapStatus>(msg) {
                Ok(status) => {
                    let uuid = *status.data.uuid();
                    if let Err(e) = save_stats_swap(&ctx, status.data).await {
                        error!("Error saving the swap {} status: {}", id_for_log(&uuid), e);
                    }
                },
                Err(swap_status_err) => {
                    error!("Couldn't deserialize 'SwapMsg': {:?}", swap_msg_err);
                    error!("Couldn't deserialize 'SwapStatus': {:?}", swap_status_err);
                },
            };
            // Drop it to avoid dead_code warning
            drop(swap_msg_err);
            return;
        },
    };

    debug!("Processing swap msg {:?} for uuid {}", msg, id_for_log(&uuid));
    let swap_ctx = SwapsContext::from_ctx(&ctx).unwrap();
    let mut msgs = swap_ctx.swap_msgs.lock().unwrap();
    if let Some(msg_store) = msgs.get_mut(&uuid) {
        if msg_store.accept_only_from.bytes == msg.2.unprefixed() {
            match msg.0 {
                SwapMsg::Negotiation(data) => msg_store.negotiation = Some(data),
                SwapMsg::NegotiationReply(data) => msg_store.negotiation_reply = Some(data),
                SwapMsg::Negotiated(negotiated) => msg_store.negotiated = Some(negotiated),
                SwapMsg::TakerFee(taker_fee) => msg_store.taker_fee = Some(taker_fee),
                SwapMsg::MakerPayment(maker_payment) => msg_store.maker_payment = Some(maker_payment),
                SwapMsg::TakerPayment(taker_payment) => msg_store.taker_payment = Some(taker_payment),
            }
        } else {
            warn!("Received message from unexpected sender for swap {}", id_for_log(&uuid));
        }
    }
}

pub fn swap_topic(uuid: &Uuid) -> String { pub_sub_topic(SWAP_PREFIX, &uuid.to_string()) }

/// Formats and returns a topic format for `txhlp`.
///
/// # Usage
/// ```ignore
/// let topic = tx_helper_topic("BTC");
/// // Returns topic format `txhlp/BTC` as String type.
/// ```
#[inline(always)]
pub fn tx_helper_topic(coin: &str) -> String { pub_sub_topic(TX_HELPER_PREFIX, coin) }

/// Returns the P2P topic for a V2 swap: `swapv2/<uuid>`.
pub fn swap_v2_topic(uuid: &Uuid) -> String { pub_sub_topic(SWAP_V2_PREFIX, &uuid.to_string()) }

// ────────────────────────────────────────────────────────────────────────────
// V2 swap P2P messaging (protobuf / prost)
// ────────────────────────────────────────────────────────────────────────────

/// Broadcast a V2 swap protobuf message once on the given topic.
pub fn broadcast_swap_v2_message<T: prost::Message>(
    ctx: &MmArc,
    topic: String,
    msg: &T,
    p2p_keypair: &Option<KeyPair>,
) {
    use prost::Message;

    let (p2p_private, from) = match p2p_keypair {
        Some(kp) => (kp.private_bytes(), Some(kp.libp2p_peer_id())),
        None => (ctx.secp256k1_key_pair().private().secret.take(), None),
    };
    let encoded_msg = msg.encode_to_vec();

    let secp_secret = SecretKey::from_slice(&p2p_private).expect("valid secret key");
    let secp_message =
        secp256k1::Message::from_digest_slice(sha256(&encoded_msg).as_slice()).expect("sha256 is 32 bytes hash");
    let signature = SECP_SIGN.sign_ecdsa(&secp_message, &secp_secret);

    let signed_message = SignedMessage {
        from: PublicKey::from_secret_key(&*SECP_SIGN, &secp_secret).serialize().into(),
        signature: signature.serialize_compact().into(),
        payload: encoded_msg,
    };
    broadcast_p2p_msg(ctx, vec![topic], signed_message.encode_to_vec(), from);
}

/// Spawns the loop that broadcasts a protobuf message every `interval_sec` seconds,
/// returning the AbortOnDropHandle to stop it.
pub fn broadcast_swap_v2_msg_every<T: prost::Message + 'static>(
    ctx: MmArc,
    topic: String,
    msg: T,
    interval_sec: f64,
    p2p_keypair: Option<KeyPair>,
) -> AbortOnDropHandle {
    let fut = async move {
        loop {
            broadcast_swap_v2_message(&ctx, topic.clone(), &msg, &p2p_keypair);
            Timer::sleep(interval_sec).await;
        }
    };
    let (abortable, abort_handle) = abortable(fut);
    spawn(abortable.unwrap_or_else(|_| ()));
    AbortOnDropHandle(abort_handle)
}

/// The delay between the fast broadcasts at the start of a two-phase repeat (seconds).
pub(crate) const TWO_PHASE_FAST_INTERVAL: f64 = 30.0;

/// How long after its first broadcast a two-phase repeat keeps the fast delay (seconds).
pub(crate) const TWO_PHASE_FAST_WINDOW: f64 = 180.0;

/// The delay before the next broadcast of a two-phase repeat, after the broadcast made `elapsed_sec` seconds after
/// the first one: [`TWO_PHASE_FAST_INTERVAL`] while `elapsed_sec` is less than [`TWO_PHASE_FAST_WINDOW`], else
/// [`TX_INFO_SEND_INTERVAL`]. The broadcasts are therefore at 0, 30, 60, 90, 120, 150 and 180 s, then every 600 s
/// after the one at 180 s.
pub(crate) fn two_phase_send_delay(elapsed_sec: f64) -> f64 {
    if elapsed_sec < TWO_PHASE_FAST_WINDOW {
        TWO_PHASE_FAST_INTERVAL
    } else {
        TX_INFO_SEND_INTERVAL
    }
}

/// Spawns the loop that broadcasts a protobuf message at once and then on the two-phase schedule of
/// [`two_phase_send_delay`], returning the AbortOnDropHandle to stop it. The fast window counts from this first
/// broadcast, so a repeat started again, for example after a resume, starts with the fast delays again.
pub(crate) fn broadcast_swap_v2_msg_two_phase<T: prost::Message + 'static>(
    ctx: MmArc,
    topic: String,
    msg: T,
    p2p_keypair: Option<KeyPair>,
) -> AbortOnDropHandle {
    repeat_on_two_phase_schedule(
        move || broadcast_swap_v2_message(&ctx, topic.clone(), &msg, &p2p_keypair),
        Timer::sleep,
    )
}

/// Spawns the loop that calls `broadcast` at once and then after each delay of [`two_phase_send_delay`], waited
/// through `sleep`, returning the AbortOnDropHandle to stop it. The time since the first broadcast is the sum of the
/// delays waited so far. `sleep` is the clock: [`Timer::sleep`] in the node, an injected one in the tests.
fn repeat_on_two_phase_schedule<B, S, F>(mut broadcast: B, mut sleep: S) -> AbortOnDropHandle
where
    B: FnMut() + Send + 'static,
    S: FnMut(f64) -> F + Send + 'static,
    F: std::future::Future<Output = ()> + Send + 'static,
{
    let fut = async move {
        let mut elapsed_sec = 0.0;
        loop {
            broadcast();
            let delay = two_phase_send_delay(elapsed_sec);
            sleep(delay).await;
            elapsed_sec += delay;
        }
    };
    let (abortable, abort_handle) = abortable(fut);
    spawn(abortable.unwrap_or_else(|_| ()));
    AbortOnDropHandle(abort_handle)
}

/// Processes messages received during execution of the upgraded swap protocol.
///
/// Decodes the protobuf `SignedMessage` envelope, verifies the secp256k1 signature
/// and the sender identity, then routes the inner `SwapMessage` variant to the
/// appropriate slot in the per-swap `SwapV2MsgStore`.
pub fn process_swap_v2_msg(ctx: MmArc, topic: &str, msg: &[u8]) -> Result<(), String> {
    use prost::Message;

    let uuid = Uuid::from_str(topic).map_err(|e| format!("Invalid UUID in V2 swap topic: {}", e))?;

    let swap_ctx = SwapsContext::from_ctx(&ctx).map_err(|e| e.to_string())?;
    let mut msgs = swap_ctx.swap_v2_msgs.lock().unwrap();
    if let Some(msg_store) = msgs.get_mut(&uuid) {
        let signed_message =
            SignedMessage::decode(msg).map_err(|e| format!("Failed to decode SignedMessage: {}", e))?;

        let pubkey =
            PublicKey::from_slice(&signed_message.from).map_err(|e| format!("Invalid sender pubkey: {}", e))?;
        if pubkey != msg_store.accept_only_from {
            return Err(format!("Unexpected sender: {}", pubkey));
        }

        let signature =
            Signature::from_compact(&signed_message.signature).map_err(|e| format!("Invalid signature: {}", e))?;
        let secp_message = secp256k1::Message::from_digest_slice(sha256(&signed_message.payload).as_slice())
            .expect("sha256 is 32 bytes hash");

        SECP_VERIFY
            .verify_ecdsa(&secp_message, &signature, &pubkey)
            .map_err(|e| format!("Signature verification failed: {}", e))?;

        let swap_message = SwapMessage::decode(signed_message.payload.as_slice())
            .map_err(|e| format!("Failed to decode SwapMessage: {}", e))?;

        let uuid_from_message =
            Uuid::from_slice(&swap_message.swap_uuid).map_err(|e| format!("Invalid swap_uuid in message: {}", e))?;

        if uuid_from_message != uuid {
            return Err(format!(
                "uuid from message {} doesn't match uuid from topic {}",
                id_for_log(&uuid_from_message),
                id_for_log(&uuid)
            ));
        }

        debug!(
            "Processing swap v2 msg {:?} for uuid {}",
            swap_message,
            id_for_log(&uuid)
        );
        match swap_message.inner {
            Some(swap_message::Inner::MakerNegotiation(data)) => msg_store.maker_negotiation = Some(data),
            Some(swap_message::Inner::TakerNegotiation(data)) => msg_store.taker_negotiation = Some(data),
            Some(swap_message::Inner::MakerNegotiated(data)) => msg_store.maker_negotiated = Some(data),
            Some(swap_message::Inner::TakerFundingInfo(data)) => msg_store.taker_funding = Some(data),
            Some(swap_message::Inner::MakerPaymentInfo(data)) => msg_store.maker_payment = Some(data),
            Some(swap_message::Inner::TakerPaymentInfo(data)) => msg_store.taker_payment = Some(data),
            Some(swap_message::Inner::TakerPaymentSpendPreimage(data)) => {
                msg_store.taker_payment_spend_preimage = Some(data)
            },
            None => return Err("swap_message.inner is None".into()),
        }
    }
    Ok(())
}

/// Wait for a specific V2 swap message, polling the per-swap store.
///
/// The `getter` closure extracts the desired message from the store and returns
/// `Some(T)` once it arrives. Returns `Err` on timeout.
pub async fn recv_swap_v2_msg<T>(
    ctx: MmArc,
    mut getter: impl FnMut(&mut SwapV2MsgStore) -> Option<T>,
    uuid: &Uuid,
    timeout: u64,
) -> Result<T, String> {
    let started = now_ms() / 1000;
    let timeout = BASIC_COMM_TIMEOUT + timeout;
    let wait_until = started + timeout;
    loop {
        Timer::sleep(1.).await;
        let swap_ctx = SwapsContext::from_ctx(&ctx).unwrap();
        let mut msgs = swap_ctx.swap_v2_msgs.lock().unwrap();
        if let Some(store) = msgs.get_mut(uuid) {
            if let Some(msg) = getter(store) {
                return Ok(msg);
            }
        }
        let now = now_ms() / 1000;
        if now > wait_until {
            return ERR!("V2 swap msg timeout ({} > {})", now - started, timeout);
        }
    }
}

/// CRD ch.28 R16a, T4a (a): the swap messages the node sends pass the bounds check.
#[cfg(test)]
mod t4a_bounded_reading_tests {
    use super::*;
    use common::msgpack_bounds::{check_msgpack_bounds, max_nesting_depth, MAX_PEER_NESTING};
    use mm2_p2p::{decode_signed, encode_and_sign, encode_message};

    #[test]
    fn t4a_a_swap_messages_nest_within_half_the_bound() {
        let negotiation = NegotiationDataMsg::V3(NegotiationDataV3 {
            started_at: 1,
            payment_locktime: 2,
            secret_hash: vec![0; 20],
            maker_coin_swap_contract: vec![1; 20],
            taker_coin_swap_contract: vec![1; 20],
            maker_coin_htlc_pub: vec![1; 33],
            taker_coin_htlc_pub: vec![1; 33],
        });
        let messages = [
            SwapMsg::Negotiation(negotiation.clone()),
            SwapMsg::NegotiationReply(negotiation),
            SwapMsg::Negotiated(true),
            SwapMsg::TakerFee(vec![7; 250]),
            SwapMsg::MakerPayment(vec![8; 250]),
            SwapMsg::TakerPayment(vec![9; 250]),
        ];
        for (i, message) in messages.iter().enumerate() {
            let payload = encode_message(message).unwrap();
            let envelope = encode_and_sign(message, &[3; 32]).unwrap();
            for (what, encoded) in [("payload", &payload), ("envelope", &envelope)] {
                assert_eq!(check_msgpack_bounds(encoded), Ok(encoded.len()), "{i} {what}");
                let depth = max_nesting_depth(encoded);
                println!("t4a depth SwapMsg {i} {what}: {depth}");
                assert!(depth <= MAX_PEER_NESTING / 2, "{i} {what}: depth {depth}");
            }
            decode_signed::<SwapMsg>(&envelope).unwrap();
        }
    }
}

/// The two-phase schedule of the taker's funding-information and payment-spend-preimage repeats, and its loop on an
/// injected clock: no test waits the real delays.
#[cfg(all(test, not(target_arch = "wasm32")))]
mod two_phase_repeat_tests {
    use super::super::swap_v2_common::NEGOTIATION_TIMEOUT_SEC;
    use super::*;
    use common::block_on;
    use futures::channel::{mpsc, oneshot};
    use futures::StreamExt;

    /// The broadcast times of the schedule alone, from the first broadcast at 0 s.
    fn schedule_times(count: usize) -> Vec<f64> {
        let mut times = Vec::with_capacity(count);
        let mut at = 0.0;
        for _ in 0..count {
            times.push(at);
            at += two_phase_send_delay(at);
        }
        times
    }

    /// Runs the repeat with an injected clock for `sleeps` waits and then drops its handle while the repeat waits.
    /// Returns the time on the injected clock of each broadcast, checked to come before each wait. Panics with a fixed
    /// text if the repeat goes on after its handle is dropped.
    fn broadcasts_on_injected_clock(sleeps: usize) -> Vec<f64> {
        let clock = Arc::new(Mutex::new(0.0_f64));
        let broadcasts = Arc::new(Mutex::new(Vec::new()));
        let (requests_tx, mut requests) = mpsc::unbounded::<(f64, oneshot::Sender<()>)>();
        let handle = {
            let (clock, broadcasts) = (clock.clone(), broadcasts.clone());
            repeat_on_two_phase_schedule(
                move || {
                    let now = *clock.lock().unwrap();
                    broadcasts.lock().unwrap().push(now);
                },
                move |delay| {
                    let (wake, woken) = oneshot::channel();
                    let _ = requests_tx.unbounded_send((delay, wake));
                    async move {
                        let _ = woken.await;
                    }
                },
            )
        };
        block_on(async {
            let mut held_wake = None;
            for waited in 0..sleeps {
                let (delay, wake) = requests
                    .next()
                    .await
                    .expect("the repeat stopped before its handle was dropped");
                assert_eq!(
                    broadcasts.lock().unwrap().len(),
                    waited + 1,
                    "a wait came without the broadcast before it"
                );
                if waited + 1 == sleeps {
                    held_wake = Some(wake);
                } else {
                    *clock.lock().unwrap() += delay;
                    wake.send(()).expect("the repeat dropped its wait");
                }
            }
            drop(handle);
            assert!(
                requests.next().await.is_none(),
                "the repeat runs on after the handle is dropped"
            );
            let wake = held_wake.expect("the test held no wait");
            assert!(wake.send(()).is_err(), "the wait of the repeat outlived the handle");
        });
        let times = broadcasts.lock().unwrap().clone();
        assert_eq!(times.len(), sleeps, "the repeat broadcast after the handle was dropped");
        times
    }

    #[test]
    fn two_phase_schedule_is_30_s_for_180_s_then_600_s() {
        assert_eq!(TWO_PHASE_FAST_INTERVAL, 30.0, "the fast delay is not 30 s");
        assert_eq!(TWO_PHASE_FAST_WINDOW, 180.0, "the fast window is not 180 s");
        assert_eq!(TX_INFO_SEND_INTERVAL, 600.0, "the slow delay is not 600 s");
        assert_eq!(
            schedule_times(10),
            [0.0, 30.0, 60.0, 90.0, 120.0, 150.0, 180.0, 780.0, 1380.0, 1980.0],
            "the schedule is not 30 s up to 180 s, then 600 s"
        );
    }

    /// The boundary rule: the delay after a broadcast made less than 180 s after the first one is 30 s, so there is a
    /// broadcast exactly at 180 s; the delay after the broadcast at 180 s and every later one is 600 s.
    #[test]
    fn two_phase_schedule_boundary_is_a_broadcast_at_180_s_then_600_s() {
        assert_eq!(two_phase_send_delay(150.0), 30.0, "the delay after 150 s is not 30 s");
        assert_eq!(
            two_phase_send_delay(179.9),
            30.0,
            "the delay just before 180 s is not 30 s"
        );
        assert_eq!(two_phase_send_delay(180.0), 600.0, "the delay after 180 s is not 600 s");
        assert_eq!(two_phase_send_delay(780.0), 600.0, "the delay after 780 s is not 600 s");
    }

    #[test]
    fn two_phase_repeat_broadcasts_in_order_and_stops_with_its_handle() {
        assert_eq!(
            broadcasts_on_injected_clock(9),
            schedule_times(9),
            "the loop does not broadcast on the two-phase schedule"
        );
    }

    /// A receiver that misses the first broadcast still gets the message within the maker's receive budget of
    /// 180 s (90 s plus the 90 s grace), which the flat 600 s interval did not give it.
    #[test]
    fn two_phase_repeat_reaches_a_receiver_that_missed_the_first_broadcast_in_budget() {
        let budget = (BASIC_COMM_TIMEOUT + NEGOTIATION_TIMEOUT_SEC) as f64;
        assert_eq!(budget, 180.0, "the maker's receive budget is not 180 s");
        let times = broadcasts_on_injected_clock(3);
        let received_at = times[1];
        assert!(received_at <= budget, "the second broadcast comes after the budget");
        assert!(
            TX_INFO_SEND_INTERVAL > budget,
            "the flat interval would already meet the budget"
        );
    }
}
