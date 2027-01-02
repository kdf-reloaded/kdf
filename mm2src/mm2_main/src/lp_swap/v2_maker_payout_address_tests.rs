//! The address a version-two taker pays the maker at, in the taker's machine. The maker sends its taker-coin address
//! in its negotiation and builds and checks its payout with it, so the taker maps that value through its coin
//! ([`coins::TakerCoinSwapOpsV2::maker_payout_address_v2`]) and never uses its own address there. The taker checks
//! the value at negotiation, before it answers, and maps it again at the spend preimage, for a record resumed from
//! before that check.
//!
//! The spend preimage step runs only after both payments, which these tests cannot reach by a run, so the mapping of
//! that step is tested through its helper [`maker_payout_address`], and its use in the step is pinned on the state
//! source, as in `swap_v2_visibility_tests.rs`. The check at negotiation is tested by runs of the taker's machine over
//! scripted daemons.

use super::secret_hash_algo_selection_tests::with_real_coins::{evm, EvmStub};
use super::swap_v2_common::{AbortReason, TakerSwapStorage};
use super::swap_v2_pb::{MakerNegotiated, MakerNegotiation};
use super::swap_v2_start::start_taker_swap_v2;
use super::swap_v2_start_tests::{assert_released, fresh_start, node_with_network};
use super::taker_swap_v2::{maker_payout_address, TakerSwapEvent, MAKER_PAYOUT_ADDRESS_REFUSED};
use super::v2_start_read_reasons_tests::{assert_nothing_sent, first_stored_event, Daemon, BLOCK, BLOCK_AND_SEND_FEE};
use super::SwapsContext;
use coins::utxo::utxo_standard::UtxoStandardCoin;
use coins::{CommonSwapOpsV2, MmCoinEnum, ParseCoinAssocTypes};
use common::block_on;
use futures::channel::mpsc;
use mm2_core::mm_ctx::MmArc;
use mm2_p2p::atomicdex_behaviour::AdexBehaviourCmd;
use mm2_state_machine::storable_state_machine::StateMachineStorage;
use serde_json::json;
use std::time::Duration;
use uuid::Uuid;

/// The unspent output the daemons of the runs list.
const UNSPENTS: &[&str] = &["100"];

/// The start time and lock duration of [`fresh_start`].
const STARTED_AT: u64 = 1_800_000_000;
const LOCK_DURATION: u64 = 7800;

fn utxo(coin: &MmCoinEnum) -> UtxoStandardCoin {
    match coin {
        MmCoinEnum::UtxoCoin(coin) => coin.clone(),
        other => panic!("not a UTXO coin: {}", other.ticker()),
    }
}

/// The UTXO coin `ticker` of the node `ctx` with the private key `key`, over no daemon.
fn utxo_coin_with_key(ctx: &MmArc, ticker: &str, key: &[u8; 32]) -> UtxoStandardCoin {
    let confpath = std::env::temp_dir().join(format!("kdf-v2-maker-payout-{}.conf", Uuid::new_v4()));
    // No daemon listens on port 1.
    std::fs::write(&confpath, "rpcuser=user\nrpcpassword=password\nrpcport=1\n").unwrap();
    let conf = json!({
        "coin": ticker, "asset": ticker, "txfee": 1000, "decimals": 8, "confpath": confpath.to_str().unwrap(),
    });
    let params = coins::utxo::UtxoActivationParams::from_legacy_req(&json!({ "method": "enable" })).unwrap();
    let coin = block_on(coins::utxo::utxo_standard::utxo_standard_coin_with_priv_key(
        ctx, ticker, &conf, &params, key,
    ))
    .unwrap();
    std::fs::remove_file(confpath).unwrap();
    coin
}

/// What the maker's first state sends as its taker-coin address: its address as `Display` writes it.
fn sent_address<T: ParseCoinAssocTypes + Sync>(maker_coin: &T) -> String {
    format!("{}", block_on(maker_coin.try_my_addr()).unwrap())
}

// The helper of the spend preimage step --------------------------------------------------------------------------

/// The helper maps the maker's sent address of a UTXO taker coin to the maker's address, not to the taker's own.
#[test]
fn v2_maker_payout_address_helper_takes_the_makers_negotiated_address() {
    let (ctx, _rx) = node_with_network();
    let taker_coin = utxo_coin_with_key(&ctx, "T", &[1; 32]);
    let maker_coin = utxo_coin_with_key(&ctx, "T", &[2; 32]);
    let makers_own = block_on(maker_coin.try_my_addr()).unwrap();
    let takers_own = block_on(taker_coin.try_my_addr()).unwrap();
    assert!(makers_own != takers_own, "the two coins have the same address");
    let maker_pub = maker_coin.try_derive_htlc_pubkey_v2(&[]).unwrap();

    let mapped = maker_payout_address(&taker_coin, &sent_address(&maker_coin), &maker_pub);
    assert!(
        matches!(&mapped, Ok(address) if *address == makers_own),
        "the helper does not give the maker's negotiated address"
    );
}

/// A value the UTXO taker coin refuses gives `FailedToParseAddress` with the fixed text, which holds no part of it.
#[test]
fn v2_maker_payout_address_helper_refuses_with_the_fixed_reason() {
    let (ctx, _rx) = node_with_network();
    let taker_coin = utxo_coin_with_key(&ctx, "T", &[1; 32]);
    let maker_pub = taker_coin.try_derive_htlc_pubkey_v2(&[]).unwrap();
    for value in ["", "not an address", "0x0"] {
        let refused = maker_payout_address(&taker_coin, value, &maker_pub);
        assert!(
            matches!(
                &refused,
                Err(AbortReason::FailedToParseAddress(text)) if text == MAKER_PAYOUT_ADDRESS_REFUSED
            ),
            "a refused value does not give the fixed reason"
        );
    }
}

/// With an EVM taker coin and the value an EVM maker really sends, its address as `Display` writes it, the helper
/// does not refuse: it gives the address of the maker's taker-coin public key.
#[test]
fn v2_maker_payout_address_helper_does_not_refuse_an_evm_makers_value() {
    let ctx = mm2_core::mm_ctx::MmCtxBuilder::new().into_mm_arc();
    let node = EvmStub::start();
    let eth = match evm(
        &ctx,
        &node,
        json!({ "coin": "ETH", "mm2": 1, "protocol": { "type": "ETH" } }),
    ) {
        MmCoinEnum::EthCoin(coin) => coin,
        other => panic!("not an EVM coin: {}", other.ticker()),
    };
    let maker_pub = eth.derive_htlc_pubkey_v2(&[]);
    let makers_own = block_on(eth.my_addr());

    let mapped = maker_payout_address(&eth, &sent_address(&eth), &maker_pub);
    assert!(
        matches!(&mapped, Ok(address) if *address == makers_own),
        "the EVM maker's sent value is refused or gives another address"
    );
}

// The source of the two steps ----------------------------------------------------------------------------------

/// The body of the state whose `State` impl has the header `header`, up to the next `impl`.
fn state_body<'a>(source: &'a str, header: &str) -> &'a str {
    let at = source.find(header).expect("the state is missing");
    let body = &source[at + header.len()..];
    let end = body.find("\nimpl").unwrap_or(body.len());
    &body[..end]
}

/// Where `needle` is in `body`; it must be there exactly once.
fn once_at(body: &str, needle: &str) -> usize {
    assert!(
        body.matches(needle).count() == 1,
        "a pinned text is not there exactly once"
    );
    body.find(needle).unwrap()
}

/// The spend preimage step takes the maker's address from the negotiated value through the helper, ends a refused
/// value in the payment refund with the helper's reason, and no longer asks the taker's own address.
#[test]
fn v2_maker_payout_address_preimage_step_uses_the_negotiated_address() {
    let body = state_body(
        include_str!("taker_swap_v2.rs"),
        "T: MmCoin + TakerCoinSwapOpsV2> State for TakerPaymentSent<M, T> {",
    );
    assert!(
        !body.contains("try_my_addr"),
        "the preimage step asks the taker's own address"
    );
    let helper_at = once_at(
        body,
        "let maker_address = match maker_payout_address(\n            &sm.taker_coin,\n            &self.negotiation_data.taker_coin_address,\n            &maker_taker_coin_pub,\n        ) {",
    );
    let refund_at = once_at(
        body,
        "Err(reason) => return self.abort_to_payment_refund_required(reason, sm).await,",
    );
    let args_at = once_at(body, "maker_address: &maker_address,");
    let preimage_at = once_at(body, "gen_taker_payment_spend_preimage(");
    let order = [helper_at, refund_at, args_at, preimage_at];
    assert!(
        order.windows(2).all(|pair| pair[0] < pair[1]),
        "the preimage step is not in the pinned order"
    );
}

/// The negotiation step checks the maker's address with the coin's mapping after the public-key parses and before
/// the taker's answer is built and sent.
#[test]
fn v2_maker_payout_address_is_checked_before_the_taker_answers() {
    let body = state_body(
        include_str!("taker_swap_v2.rs"),
        "T: MmCoin + TakerCoinSwapOpsV2> State for Initialized<M, T> {",
    );
    let pub_at = once_at(body, ".parse_pubkey(&maker_negotiation.taker_coin_htlc_pub)");
    let check_at = once_at(
        body,
        ".maker_payout_address_v2(&maker_negotiation.taker_coin_address, &maker_taker_coin_pub)",
    );
    let reason_at = once_at(
        body,
        "let reason = AbortReason::NegotiationFailed(MAKER_PAYOUT_ADDRESS_REFUSED.into());\n            return Self::change_state(Aborted::new(reason), sm).await;",
    );
    let answer_at = once_at(body, "taker_negotiation::Action::Continue(");
    let send_at = once_at(body, "broadcast_swap_v2_msg_every(");
    let order = [pub_at, check_at, reason_at, answer_at, send_at];
    assert!(
        order.windows(2).all(|pair| pair[0] < pair[1]),
        "the negotiation step is not in the pinned order"
    );
}

// Runs of the check at negotiation -----------------------------------------------------------------------------

/// How many messages the node published so far.
fn published(rx: &mut mpsc::Receiver<AdexBehaviourCmd>) -> usize {
    let mut count = 0;
    while let Ok(cmd) = rx.try_recv() {
        if matches!(
            cmd,
            AdexBehaviourCmd::PublishMsg { .. } | AdexBehaviourCmd::PublishMsgFrom { .. }
        ) {
            count += 1;
        }
    }
    count
}

/// A maker negotiation that passes every check of the taker before the address: `taker_coin_address` is the value
/// under test.
fn maker_negotiation(maker_coin: &MmCoinEnum, taker_coin: &MmCoinEnum, taker_coin_address: String) -> MakerNegotiation {
    MakerNegotiation {
        started_at: STARTED_AT,
        payment_locktime: STARTED_AT + 2 * LOCK_DURATION,
        secret_hash: vec![0x11; 20],
        maker_coin_htlc_pub: utxo(maker_coin).try_derive_htlc_pubkey_v2_bytes(&[]).unwrap(),
        taker_coin_htlc_pub: utxo(taker_coin).try_derive_htlc_pubkey_v2_bytes(&[]).unwrap(),
        maker_coin_swap_contract: None,
        taker_coin_swap_contract: None,
        taker_coin_address,
    }
}

/// Puts `store` into the inbox of the running swap `uuid`.
fn deliver(ctx: &MmArc, uuid: Uuid, store: impl FnOnce(&mut super::SwapV2MsgStore)) {
    let swap_ctx = SwapsContext::from_ctx(ctx).unwrap();
    let mut inboxes = swap_ctx.swap_v2_msgs.lock().unwrap();
    let Some(inbox) = inboxes.get_mut(&uuid) else {
        panic!("the running swap has no inbox");
    };
    store(inbox);
}

/// A run of the taker's machine up to its wait for the maker negotiation, over scripted daemons of the maker coin
/// `M` and the taker coin `T`.
struct Run {
    ctx: MmArc,
    rx: mpsc::Receiver<AdexBehaviourCmd>,
    m: MmCoinEnum,
    t: MmCoinEnum,
    uuid: Uuid,
    daemons: [Daemon; 2],
    thread: std::thread::JoinHandle<()>,
}

impl Run {
    fn start(case: &str) -> Run {
        let (ctx, rx) = node_with_network();
        let maker_daemon = Daemon::start_listing(BLOCK, UNSPENTS);
        let taker_daemon = Daemon::start_listing(BLOCK_AND_SEND_FEE, UNSPENTS);
        let m = maker_daemon.coin(&ctx, "M", false);
        let t = taker_daemon.coin(&ctx, "T", false);
        let uuid = Uuid::new_v4();
        let thread = {
            let (ctx, m, t) = (ctx.clone(), m.clone(), t.clone());
            std::thread::spawn(move || block_on(start_taker_swap_v2(fresh_start(&ctx, uuid, &m, &t), (&m, &t))))
        };
        match first_stored_event(&TakerSwapStorage::new(ctx.clone()), uuid) {
            Some(TakerSwapEvent::Initialized { .. }) => (),
            Some(_) => panic!("{case}: the first event is not Initialized"),
            None => panic!("{case}: no event was stored"),
        }
        Run {
            ctx,
            rx,
            m,
            t,
            uuid,
            daemons: [maker_daemon, taker_daemon],
            thread,
        }
    }

    /// The events of the ended run, after its machine stopped; nothing of the swap is held any more and nothing was
    /// sent on chain.
    fn ended(self, case: &str) -> (Vec<TakerSwapEvent>, mpsc::Receiver<AdexBehaviourCmd>) {
        assert!(self.thread.join().is_ok(), "{case}: the run panicked");
        let repr = block_on(TakerSwapStorage::new(self.ctx.clone()).get_repr(self.uuid)).unwrap();
        assert_released(&self.ctx, self.uuid, &self.m, &self.t);
        let [maker_daemon, taker_daemon] = &self.daemons;
        assert_nothing_sent([maker_daemon, taker_daemon], case);
        (repr.events, self.rx)
    }
}

/// A maker's taker-coin address that the taker coin refuses ends the swap in `Aborted` with `NegotiationFailed` and
/// the fixed text at negotiation: the taker publishes no answer, and no funding or other transaction is sent.
#[test]
fn v2_maker_payout_address_refused_at_negotiation_aborts_before_the_funding() {
    const CASE: &str = "a refused maker address at negotiation";
    let mut run = Run::start(CASE);
    let negotiation = maker_negotiation(&run.m, &run.t, "not an address".to_owned());
    deliver(&run.ctx, run.uuid, |inbox| inbox.maker_negotiation = Some(negotiation));
    let published_before_the_end = published(&mut run.rx);

    let (events, mut rx) = run.ended(CASE);
    assert!(
        matches!(events.as_slice(), [
            TakerSwapEvent::Initialized { .. },
            TakerSwapEvent::Aborted {
                reason: AbortReason::NegotiationFailed(text)
            }
        ] if text == MAKER_PAYOUT_ADDRESS_REFUSED),
        "{CASE}: expected Initialized, then Aborted with NegotiationFailed and the fixed text"
    );
    assert!(
        published_before_the_end + published(&mut rx) == 0,
        "{CASE}: the taker published a message"
    );
}

/// The control of the case above: with the address a maker of the taker coin sends, the check passes and the taker
/// publishes its answer. The maker then refuses the negotiation, so the run ends before the funding.
#[test]
fn v2_maker_payout_address_taken_at_negotiation_lets_the_taker_answer() {
    const CASE: &str = "a taken maker address at negotiation";
    let mut run = Run::start(CASE);
    let makers_coin = utxo_coin_with_key(&run.ctx, "T", &[2; 32]);
    let negotiation = maker_negotiation(&run.m, &run.t, sent_address(&makers_coin));
    deliver(&run.ctx, run.uuid, |inbox| inbox.maker_negotiation = Some(negotiation));

    let mut answers = 0;
    for _ in 0..300 {
        answers += published(&mut run.rx);
        if answers > 0 {
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(answers > 0, "{CASE}: the taker did not publish its answer");
    deliver(&run.ctx, run.uuid, |inbox| {
        inbox.maker_negotiated = Some(MakerNegotiated {
            negotiated: false,
            reason: Some("the maker of the test refuses".to_owned()),
        })
    });

    let (events, _rx) = run.ended(CASE);
    assert!(
        matches!(events.as_slice(), [
            TakerSwapEvent::Initialized { .. },
            TakerSwapEvent::Aborted {
                reason: AbortReason::MakerAborted(_)
            }
        ]),
        "{CASE}: expected Initialized, then Aborted with MakerAborted"
    );
}
