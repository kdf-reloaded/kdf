//! CRD ch.52 T32: the volume entry and the send-fee entry of R58 in one ledger bucket (the status note of 2026-12-22
//! after R58). The send fee's coin is the platform ticker of the trading coin, which for a UTXO coin is the trading
//! coin itself, so both entries land in the trading coin's bucket. The tests drive the state machines' own reserve,
//! release and resume code: `on_event`, `on_kickstart_event` and `clean_up_context` of machines recreated from a
//! saved log, over UTXO coins whose daemon does not answer (nothing here asks it).

use super::maker_swap_v2::{MakerSwapDbRepr, MakerSwapEvent, MakerSwapStateMachine, SerializableKeypairBytes};
use super::swap_v2_common::{MakerSwapStorage, StoredMakerNegotiationData, StoredTakerNegotiationData, StoredTradeFee,
                            StoredTx, StoredTxPreimage, SwapRecreateCtx, TakerSwapStorage};
use super::taker_swap_v2::{TakerSwapDbRepr, TakerSwapEvent, TakerSwapStateMachine};
use super::{get_locked_amount, SwapConfirmationsSettings};
use coins::utxo::utxo_standard::UtxoStandardCoin;
use common::block_on;
use common::mm_number::MmNumber;
use crypto::secret_hash_algo::SecretHashAlgo;
use mm2_core::mm_ctx::{MmArc, MmCtxBuilder};
use mm2_state_machine::storable_state_machine::StorableStateMachine;
use rpc::v1::types::{Bytes as BytesJson, H256 as H256Json};
use serde_json::json;
use uuid::Uuid;

/// The maker volume, and the taker volume and premium, of every swap of these tests.
const MAKER_VOLUME: &str = "10";
const TAKER_VOLUME: &str = "20";
pub(super) const TAKER_PREMIUM: &str = "0.1";
/// The reservable part of the fee to send the role's own payment (R58 entry 2, R62).
pub(super) const SEND_FEE: &str = "0.001";
/// The reservable part of the fee to spend the incoming payment (R64).
const HEADROOM: &str = "0.002";

fn num(s: &'static str) -> MmNumber { MmNumber::from(s) }

/// A stored trade fee of `amount` paid in `coin`, not out of the trading volume (CRD ch.52 §52.10A item 4). The
/// machines take the reservable part from the `*_reservable` members and the fee coin from the trading coin's
/// platform, so the stored coin only names the coin the fee is meant in.
pub(super) fn fee(coin: &str, amount: &'static str) -> StoredTradeFee { StoredTradeFee::of_coin(coin, num(amount)) }

pub(super) fn node() -> MmArc { node_on(8762) }

/// A node on the network `netid`. A netid with no network configuration makes the dex fee impossible to compute.
pub(super) fn node_on(netid: u16) -> MmArc {
    let dbdir = std::env::temp_dir().join(format!("kdf-v2-send-fee-{}", Uuid::new_v4()));
    MmCtxBuilder::default()
        .with_conf(json!({ "netid": netid, "dbdir": dbdir.to_str().unwrap() }))
        .with_secp256k1_key_pair(keys::KeyPair::random_compressed())
        .into_mm_arc()
}

/// The UTXO coin `ticker` of the node `ctx`, over a native daemon that answers only the wallet questions of an activation. Its platform ticker is its
/// own ticker, so the fee to send from it is filed in its own bucket.
pub(super) fn utxo_coin(ctx: &MmArc, ticker: &str) -> UtxoStandardCoin {
    let confpath = std::env::temp_dir().join(format!("kdf-v2-send-fee-{}.conf", Uuid::new_v4()));
    // The daemon answers the wallet questions of the activation and nothing else.
    let port = super::chain_places::chain_places_tests::wallet_daemon();
    std::fs::write(
        &confpath,
        format!("rpcuser=user\nrpcpassword=password\nrpcport={port}\n"),
    )
    .unwrap();
    let conf = json!({
        "coin": ticker, "asset": ticker, "txfee": 1000, "decimals": 8, "confpath": confpath.to_str().unwrap(),
    });
    let params = coins::utxo::UtxoActivationParams::from_legacy_req(&json!({ "method": "enable" })).unwrap();
    let coin = block_on(coins::utxo::utxo_standard::utxo_standard_coin_with_priv_key(
        ctx, ticker, &conf, &params, &[1; 32],
    ))
    .unwrap();
    std::fs::remove_file(confpath).unwrap();
    assert_eq!(coins::MarketCoinOps::platform_ticker(&coin), ticker);
    coin
}

fn conf_settings() -> SwapConfirmationsSettings {
    SwapConfirmationsSettings {
        maker_coin_confs: 1,
        maker_coin_nota: false,
        taker_coin_confs: 1,
        taker_coin_nota: false,
    }
}

// The maker -----------------------------------------------------------------------------------------------------

pub(super) fn maker_negotiation() -> StoredMakerNegotiationData {
    StoredMakerNegotiationData {
        taker_secret_hash: BytesJson::from(vec![1; 20]),
        taker_coin_htlc_pub: BytesJson::from(vec![2; 33]),
        maker_coin_htlc_pub: BytesJson::from(vec![3; 33]),
        taker_coin_swap_contract: None,
        maker_coin_swap_contract: None,
        taker_payment_locktime: 1,
        taker_funding_locktime: 2,
    }
}

pub(super) fn maker_initialized(send_fee: &'static str) -> MakerSwapEvent {
    MakerSwapEvent::Initialized {
        maker_coin_start_block: 1,
        taker_coin_start_block: 2,
        maker_payment_trade_fee: fee("M", SEND_FEE),
        taker_payment_spend_trade_fee: fee("T", HEADROOM),
        taker_payment_spend_headroom: num(HEADROOM),
        maker_payment_trade_fee_reservable: Some(num(send_fee)),
    }
}

pub(super) fn maker_waiting_for_taker_funding() -> MakerSwapEvent {
    MakerSwapEvent::WaitingForTakerFunding {
        maker_coin_start_block: 1,
        taker_coin_start_block: 2,
        negotiation_data: maker_negotiation(),
        maker_payment_trade_fee: fee("M", SEND_FEE),
    }
}

fn maker_taker_funding_received() -> MakerSwapEvent {
    MakerSwapEvent::TakerFundingReceived {
        maker_coin_start_block: 1,
        taker_coin_start_block: 2,
        negotiation_data: maker_negotiation(),
        taker_funding: StoredTx::with_fixed_hash(vec![0xAA]),
        maker_payment_trade_fee: fee("M", SEND_FEE),
        taker_funding_arrived_at: None,
    }
}

/// The removal event of R58 for the maker.
fn maker_payment_sent() -> MakerSwapEvent {
    MakerSwapEvent::MakerPaymentSentFundingSpendGenerated {
        maker_coin_start_block: 1,
        taker_coin_start_block: 2,
        negotiation_data: maker_negotiation(),
        maker_payment: StoredTx::with_fixed_hash(vec![0xBB]),
        taker_funding: StoredTx::with_fixed_hash(vec![0xAA]),
        funding_spend_preimage: StoredTxPreimage {
            preimage: BytesJson::from(vec![0xCC]),
            signature: BytesJson::from(vec![0xDD]),
        },
        taker_funding_premium: None,
    }
}

/// The saved events of a maker swap that stopped at `last`, in the order the swap wrote them.
fn maker_log_up_to(last: &MakerSwapEvent, send_fee: &'static str) -> Vec<MakerSwapEvent> {
    let log = [
        maker_initialized(send_fee),
        maker_waiting_for_taker_funding(),
        maker_taker_funding_received(),
        maker_payment_sent(),
    ];
    let end = log
        .iter()
        .position(|event| std::mem::discriminant(event) == std::mem::discriminant(last))
        .expect("the event is in the log");
    log[..=end].to_vec()
}

pub(super) type Maker = MakerSwapStateMachine<UtxoStandardCoin, UtxoStandardCoin>;

/// A maker machine recreated from `events`, as a resumed node builds it, and the event of the state it resumes at.
pub(super) fn maker_machine(
    ctx: &MmArc,
    maker_coin: &UtxoStandardCoin,
    taker_coin: &UtxoStandardCoin,
    events: Vec<MakerSwapEvent>,
) -> (Maker, MakerSwapEvent) {
    let uuid = Uuid::new_v4();
    let repr = MakerSwapDbRepr {
        maker_coin: coins::MarketCoinOps::ticker(maker_coin).to_owned(),
        maker_volume: num(MAKER_VOLUME),
        maker_secret: H256Json::from([0xAB; 32]),
        maker_secret_hash: BytesJson::from(vec![1; 20]),
        secret_hash_algo: SecretHashAlgo::DHASH160,
        started_at: 1_700_000_000,
        lock_duration: 7200,
        taker_coin: coins::MarketCoinOps::ticker(taker_coin).to_owned(),
        taker_volume: num(TAKER_VOLUME),
        taker_premium: num(TAKER_PREMIUM),
        dex_fee_amount: num("0.01"),
        dex_fee_burn: num("0.005"),
        conf_settings: conf_settings(),
        uuid,
        p2p_keypair: Some(SerializableKeypairBytes(vec![0xDE; 32])),
        events,
        taker_p2p_pub: BytesJson::from(vec![0x02; 33]),
        swap_version: 2,
    };
    let recreate_ctx = SwapRecreateCtx {
        maker_coin: maker_coin.clone(),
        taker_coin: taker_coin.clone(),
    };
    let (restored, state) = match block_on(Maker::recreate_machine(
        uuid,
        MakerSwapStorage::new(ctx.clone()),
        repr,
        recreate_ctx,
    )) {
        Ok(recreated) => recreated,
        Err(e) => panic!("the maker machine is recreated: {e:?}"),
    };
    (restored.into_inner(), state.get_event())
}

/// T32 bullets 1 and 2 (maker): after the initialisation event the maker coin's total is the volume plus the send
/// fee, and re-applying that event, or resuming at each event of the R63 window, leaves it the same.
#[test]
fn t32_maker_volume_and_send_fee_in_one_bucket_are_both_reserved() {
    let ctx = node();
    let (maker_coin, taker_coin) = (utxo_coin(&ctx, "M"), utxo_coin(&ctx, "T"));
    let expected = num(MAKER_VOLUME) + num(SEND_FEE);

    let (mut sm, _) = maker_machine(&ctx, &maker_coin, &taker_coin, vec![maker_initialized(SEND_FEE)]);
    sm.on_event(&maker_initialized(SEND_FEE));
    assert_eq!(
        get_locked_amount(&ctx, "M"),
        expected,
        "the maker coin holds the volume and the fee to send it"
    );
    assert_eq!(
        get_locked_amount(&ctx, "T"),
        num(HEADROOM),
        "the headroom is in the taker coin"
    );

    sm.on_event(&maker_initialized(SEND_FEE));
    assert_eq!(
        get_locked_amount(&ctx, "M"),
        expected,
        "re-applying the initialisation event"
    );
    for event in [
        maker_initialized(SEND_FEE),
        maker_waiting_for_taker_funding(),
        maker_taker_funding_received(),
    ] {
        sm.on_kickstart_event(event.clone());
        assert_eq!(
            get_locked_amount(&ctx, "M"),
            expected,
            "a resume at {event:?} on top of the live entries"
        );
    }
    sm.clean_up_context();
}

/// T32 bullet 2 (maker), on a resumed node: resuming at each event of the R63 window re-creates both entries, once.
#[test]
fn t32_maker_resume_in_the_window_recreates_the_volume_and_the_send_fee() {
    for last in [
        maker_initialized(SEND_FEE),
        maker_waiting_for_taker_funding(),
        maker_taker_funding_received(),
    ] {
        let ctx = node();
        let (maker_coin, taker_coin) = (utxo_coin(&ctx, "M"), utxo_coin(&ctx, "T"));
        let (mut sm, resumed_at) = maker_machine(&ctx, &maker_coin, &taker_coin, maker_log_up_to(&last, SEND_FEE));
        sm.on_kickstart_event(resumed_at.clone());
        assert_eq!(
            get_locked_amount(&ctx, "M"),
            num(MAKER_VOLUME) + num(SEND_FEE),
            "resumed at {resumed_at:?}"
        );
        sm.on_kickstart_event(resumed_at.clone());
        assert_eq!(
            get_locked_amount(&ctx, "M"),
            num(MAKER_VOLUME) + num(SEND_FEE),
            "resumed twice at {resumed_at:?}"
        );
        sm.clean_up_context();
    }

    // Past the window, neither entry is re-created.
    let ctx = node();
    let (maker_coin, taker_coin) = (utxo_coin(&ctx, "M"), utxo_coin(&ctx, "T"));
    let (mut sm, resumed_at) = maker_machine(
        &ctx,
        &maker_coin,
        &taker_coin,
        maker_log_up_to(&maker_payment_sent(), SEND_FEE),
    );
    sm.on_kickstart_event(resumed_at);
    assert_eq!(get_locked_amount(&ctx, "M"), MmNumber::from(0));
    sm.clean_up_context();
}

/// T32 bullet 3 (maker): the removal event of R58 removes both amounts and leaves the R64 headroom in the same bucket
/// standing. Both legs are the coin `M` here, so that the headroom, filed in the taker coin's platform coin, shares
/// the bucket of the volume and the send fee, as a token traded against its own platform coin does.
#[test]
fn t32_maker_removal_takes_both_amounts_and_leaves_the_headroom() {
    let ctx = node();
    let coin = utxo_coin(&ctx, "M");
    let (mut sm, _) = maker_machine(&ctx, &coin, &coin, vec![maker_initialized(SEND_FEE)]);

    sm.on_event(&maker_initialized(SEND_FEE));
    assert_eq!(
        get_locked_amount(&ctx, "M"),
        num(MAKER_VOLUME) + num(SEND_FEE) + num(HEADROOM),
        "three entries of one swap in one bucket"
    );

    sm.on_event(&maker_payment_sent());
    assert_eq!(
        get_locked_amount(&ctx, "M"),
        num(HEADROOM),
        "the payment is sent: the volume and the send fee go, the headroom stays"
    );

    // T32 bullet 5: termination removes every entry.
    sm.clean_up_context();
    assert_eq!(get_locked_amount(&ctx, "M"), MmNumber::from(0));
}

/// T32 bullet 3 (maker), with the coins apart: the removal event takes the send fee out of the maker coin's bucket.
#[test]
fn t32_maker_removal_takes_the_send_fee_out_of_the_trading_coin() {
    let ctx = node();
    let (maker_coin, taker_coin) = (utxo_coin(&ctx, "M"), utxo_coin(&ctx, "T"));
    let (mut sm, _) = maker_machine(&ctx, &maker_coin, &taker_coin, vec![maker_initialized(SEND_FEE)]);
    sm.on_event(&maker_initialized(SEND_FEE));
    sm.on_event(&maker_payment_sent());
    assert_eq!(get_locked_amount(&ctx, "M"), MmNumber::from(0));
    assert_eq!(get_locked_amount(&ctx, "T"), num(HEADROOM));
    sm.clean_up_context();
}

/// T32 bullets 4 and 5 (maker): with a reservable amount of zero the total is the volume alone, and termination
/// removes every entry, in every bucket.
#[test]
fn t32_maker_zero_send_fee_reserves_the_volume_alone_and_termination_clears_all() {
    let ctx = node();
    let (maker_coin, taker_coin) = (utxo_coin(&ctx, "M"), utxo_coin(&ctx, "T"));
    let (mut sm, _) = maker_machine(&ctx, &maker_coin, &taker_coin, vec![maker_initialized("0")]);
    sm.on_event(&maker_initialized("0"));
    assert_eq!(get_locked_amount(&ctx, "M"), num(MAKER_VOLUME));
    sm.clean_up_context();
    assert_eq!(get_locked_amount(&ctx, "M"), MmNumber::from(0));
    assert_eq!(get_locked_amount(&ctx, "T"), MmNumber::from(0));

    let ctx = node();
    let (maker_coin, taker_coin) = (utxo_coin(&ctx, "M"), utxo_coin(&ctx, "T"));
    let (mut sm, _) = maker_machine(&ctx, &maker_coin, &taker_coin, vec![maker_initialized(SEND_FEE)]);
    sm.on_event(&maker_initialized(SEND_FEE));
    sm.clean_up_context();
    assert_eq!(get_locked_amount(&ctx, "M"), MmNumber::from(0));
    assert_eq!(get_locked_amount(&ctx, "T"), MmNumber::from(0));
}

// The taker -----------------------------------------------------------------------------------------------------

fn taker_negotiation() -> StoredTakerNegotiationData {
    StoredTakerNegotiationData {
        maker_secret_hash: BytesJson::from(vec![1; 20]),
        maker_coin_htlc_pub: BytesJson::from(vec![2; 33]),
        taker_coin_htlc_pub: BytesJson::from(vec![3; 33]),
        maker_coin_swap_contract: None,
        taker_coin_swap_contract: None,
        maker_payment_locktime: 1,
        taker_coin_address: "addr".into(),
    }
}

pub(super) fn taker_initialized(send_fee: &'static str) -> TakerSwapEvent {
    TakerSwapEvent::Initialized {
        maker_coin_start_block: 1,
        taker_coin_start_block: 2,
        taker_payment_fee: fee("T", SEND_FEE),
        maker_payment_spend_fee: fee("M", HEADROOM),
        maker_payment_spend_headroom: num(HEADROOM),
        taker_payment_fee_reservable: Some(num(send_fee)),
        // A resumed taker takes its premium from this event, not from the record's column.
        taker_premium: num(TAKER_PREMIUM),
    }
}

fn taker_negotiated() -> TakerSwapEvent {
    TakerSwapEvent::Negotiated {
        maker_coin_start_block: 1,
        taker_coin_start_block: 2,
        negotiation_data: taker_negotiation(),
        taker_payment_fee: fee("T", SEND_FEE),
        maker_payment_spend_fee: fee("M", HEADROOM),
    }
}

/// The removal event of R58 for the taker.
fn taker_funding_sent() -> TakerSwapEvent {
    TakerSwapEvent::TakerFundingSent {
        maker_coin_start_block: 1,
        taker_coin_start_block: 2,
        negotiation_data: taker_negotiation(),
        taker_funding: StoredTx::with_fixed_hash(vec![0xAA]),
    }
}

/// The saved events of a taker swap that stopped at `last`, in the order the swap wrote them.
fn taker_log_up_to(last: &TakerSwapEvent, send_fee: &'static str) -> Vec<TakerSwapEvent> {
    let log = [taker_initialized(send_fee), taker_negotiated(), taker_funding_sent()];
    let end = log
        .iter()
        .position(|event| std::mem::discriminant(event) == std::mem::discriminant(last))
        .expect("the event is in the log");
    log[..=end].to_vec()
}

pub(super) type Taker = TakerSwapStateMachine<UtxoStandardCoin, UtxoStandardCoin>;

/// A taker machine recreated from `events`, as a resumed node builds it, and the event of the state it resumes at.
pub(super) fn taker_machine(
    ctx: &MmArc,
    maker_coin: &UtxoStandardCoin,
    taker_coin: &UtxoStandardCoin,
    events: Vec<TakerSwapEvent>,
) -> (Taker, TakerSwapEvent) {
    let uuid = Uuid::new_v4();
    let repr = TakerSwapDbRepr {
        maker_coin: coins::MarketCoinOps::ticker(maker_coin).to_owned(),
        maker_volume: num(MAKER_VOLUME),
        taker_secret: H256Json::from([0xCD; 32]),
        taker_secret_hash: BytesJson::from(vec![2; 20]),
        secret_hash_algo: SecretHashAlgo::DHASH160,
        started_at: 1_700_000_000,
        lock_duration: 7200,
        taker_coin: coins::MarketCoinOps::ticker(taker_coin).to_owned(),
        taker_volume: num(TAKER_VOLUME),
        taker_premium: num(TAKER_PREMIUM),
        dex_fee_amount: num("0.01"),
        dex_fee_burn: num("0.005"),
        conf_settings: conf_settings(),
        uuid,
        p2p_keypair: None,
        events,
        maker_p2p_pub: BytesJson::from(vec![0x03; 33]),
        swap_version: 2,
    };
    let recreate_ctx = SwapRecreateCtx {
        maker_coin: maker_coin.clone(),
        taker_coin: taker_coin.clone(),
    };
    let (restored, state) = match block_on(Taker::recreate_machine(
        uuid,
        TakerSwapStorage::new(ctx.clone()),
        repr,
        recreate_ctx,
    )) {
        Ok(recreated) => recreated,
        Err(e) => panic!("the taker machine is recreated: {e:?}"),
    };
    (restored.into_inner(), state.get_event())
}

/// The total dex-fee spend of the taker volume on netid 8762 for a pair without a discount, an exemption or a burn:
/// the volume times 1/777, well above the coins' minimum amount.
fn taker_dex_fee() -> MmNumber { MmNumber::from((20, 777)) }

/// What the taker's volume entry holds (ch.52 R58, the status note after R58, item 5): the volume, the total dex-fee
/// spend and the premium.
fn taker_volume_entry() -> MmNumber { num(TAKER_VOLUME) + taker_dex_fee() + num(TAKER_PREMIUM) }

/// T32 bullets 1 and 2 (taker): after the initialisation event the taker coin's total is the volume entry plus the
/// send fee, and re-applying that event, or resuming at each event of the R63 window, leaves it the same.
#[test]
fn t32_taker_volume_and_send_fee_in_one_bucket_are_both_reserved() {
    let ctx = node();
    let (maker_coin, taker_coin) = (utxo_coin(&ctx, "M"), utxo_coin(&ctx, "T"));
    let expected = taker_volume_entry() + num(SEND_FEE);

    let (mut sm, _) = taker_machine(&ctx, &maker_coin, &taker_coin, vec![taker_initialized(SEND_FEE)]);
    sm.on_event(&taker_initialized(SEND_FEE));
    assert_eq!(
        get_locked_amount(&ctx, "T"),
        expected,
        "the taker coin holds the volume and the fee to send it"
    );
    assert_eq!(
        get_locked_amount(&ctx, "M"),
        num(HEADROOM),
        "the headroom is in the maker coin"
    );

    sm.on_event(&taker_initialized(SEND_FEE));
    assert_eq!(
        get_locked_amount(&ctx, "T"),
        expected,
        "re-applying the initialisation event"
    );
    for event in [taker_initialized(SEND_FEE), taker_negotiated()] {
        sm.on_kickstart_event(event.clone());
        assert_eq!(
            get_locked_amount(&ctx, "T"),
            expected,
            "a resume at {event:?} on top of the live entries"
        );
    }
    sm.clean_up_context();
}

/// T32 bullet 2 (taker), on a resumed node: resuming at each event of the R63 window re-creates both entries, once.
#[test]
fn t32_taker_resume_in_the_window_recreates_the_volume_and_the_send_fee() {
    for last in [taker_initialized(SEND_FEE), taker_negotiated()] {
        let ctx = node();
        let (maker_coin, taker_coin) = (utxo_coin(&ctx, "M"), utxo_coin(&ctx, "T"));
        let (mut sm, resumed_at) = taker_machine(&ctx, &maker_coin, &taker_coin, taker_log_up_to(&last, SEND_FEE));
        sm.on_kickstart_event(resumed_at.clone());
        assert_eq!(
            get_locked_amount(&ctx, "T"),
            taker_volume_entry() + num(SEND_FEE),
            "resumed at {resumed_at:?}"
        );
        sm.on_kickstart_event(resumed_at.clone());
        assert_eq!(
            get_locked_amount(&ctx, "T"),
            taker_volume_entry() + num(SEND_FEE),
            "resumed twice at {resumed_at:?}"
        );
        sm.clean_up_context();
    }

    // Past the window, neither entry is re-created.
    let ctx = node();
    let (maker_coin, taker_coin) = (utxo_coin(&ctx, "M"), utxo_coin(&ctx, "T"));
    let (mut sm, resumed_at) = taker_machine(
        &ctx,
        &maker_coin,
        &taker_coin,
        taker_log_up_to(&taker_funding_sent(), SEND_FEE),
    );
    sm.on_kickstart_event(resumed_at);
    assert_eq!(get_locked_amount(&ctx, "T"), MmNumber::from(0));
    sm.clean_up_context();
}

/// T32 bullet 3 (taker): the removal event of R58 removes both amounts and leaves the R64 headroom in the same bucket
/// standing. Both legs are the coin `T` here, so that the headroom, filed in the maker coin's platform coin, shares
/// the bucket of the volume and the send fee.
#[test]
fn t32_taker_removal_takes_both_amounts_and_leaves_the_headroom() {
    let ctx = node();
    let coin = utxo_coin(&ctx, "T");
    let (mut sm, _) = taker_machine(&ctx, &coin, &coin, vec![taker_initialized(SEND_FEE)]);

    sm.on_event(&taker_initialized(SEND_FEE));
    assert_eq!(
        get_locked_amount(&ctx, "T"),
        taker_volume_entry() + num(SEND_FEE) + num(HEADROOM),
        "three entries of one swap in one bucket"
    );

    sm.on_event(&taker_funding_sent());
    assert_eq!(
        get_locked_amount(&ctx, "T"),
        num(HEADROOM),
        "the funding is sent: the volume and the send fee go, the headroom stays"
    );

    // T32 bullet 5: termination removes every entry.
    sm.clean_up_context();
    assert_eq!(get_locked_amount(&ctx, "T"), MmNumber::from(0));
}

/// T32 bullet 3 (taker), with the coins apart: the removal event takes the send fee out of the taker coin's bucket.
#[test]
fn t32_taker_removal_takes_the_send_fee_out_of_the_trading_coin() {
    let ctx = node();
    let (maker_coin, taker_coin) = (utxo_coin(&ctx, "M"), utxo_coin(&ctx, "T"));
    let (mut sm, _) = taker_machine(&ctx, &maker_coin, &taker_coin, vec![taker_initialized(SEND_FEE)]);
    sm.on_event(&taker_initialized(SEND_FEE));
    sm.on_event(&taker_funding_sent());
    assert_eq!(get_locked_amount(&ctx, "T"), MmNumber::from(0));
    assert_eq!(get_locked_amount(&ctx, "M"), num(HEADROOM));
    sm.clean_up_context();
}

/// T32 bullets 4 and 5 (taker): with a reservable amount of zero the total is the volume entry alone, and
/// termination removes every entry, in every bucket.
#[test]
fn t32_taker_zero_send_fee_reserves_the_volume_alone_and_termination_clears_all() {
    let ctx = node();
    let (maker_coin, taker_coin) = (utxo_coin(&ctx, "M"), utxo_coin(&ctx, "T"));
    let (mut sm, _) = taker_machine(&ctx, &maker_coin, &taker_coin, vec![taker_initialized("0")]);
    sm.on_event(&taker_initialized("0"));
    assert_eq!(get_locked_amount(&ctx, "T"), taker_volume_entry());
    sm.clean_up_context();
    assert_eq!(get_locked_amount(&ctx, "T"), MmNumber::from(0));
    assert_eq!(get_locked_amount(&ctx, "M"), MmNumber::from(0));

    let ctx = node();
    let (maker_coin, taker_coin) = (utxo_coin(&ctx, "M"), utxo_coin(&ctx, "T"));
    let (mut sm, _) = taker_machine(&ctx, &maker_coin, &taker_coin, vec![taker_initialized(SEND_FEE)]);
    sm.on_event(&taker_initialized(SEND_FEE));
    sm.clean_up_context();
    assert_eq!(get_locked_amount(&ctx, "T"), MmNumber::from(0));
    assert_eq!(get_locked_amount(&ctx, "M"), MmNumber::from(0));
}

// T33: the taker's dex fee ----------------------------------------------------------------------------------------

/// T33 bullet 1: with a dex fee that is not zero, after the initialisation event the taker coin's volume entry is the
/// taker volume plus the total dex-fee spend plus the premium. A send fee of zero leaves the volume entry alone in the
/// bucket.
#[test]
fn t33_taker_volume_entry_holds_the_dex_fee() {
    let ctx = node();
    let (maker_coin, taker_coin) = (utxo_coin(&ctx, "M"), utxo_coin(&ctx, "T"));
    assert!(taker_dex_fee() > MmNumber::from(0));
    let (mut sm, _) = taker_machine(&ctx, &maker_coin, &taker_coin, vec![taker_initialized("0")]);
    sm.on_event(&taker_initialized("0"));
    assert_eq!(
        get_locked_amount(&ctx, "T"),
        num(TAKER_VOLUME) + taker_dex_fee() + num(TAKER_PREMIUM)
    );
    sm.clean_up_context();
}

/// A running taker's volume entry, the premium included, counts for the start of every other swap: what the room
/// check and the balance check of a second start take as locked by the other swaps (`get_locked_amount_by_other_swaps`)
/// holds the running taker's volume, dex fee, premium and send fee, so a second concurrent start does not undercount.
/// The swap's own check leaves its entries out.
#[test]
fn a_running_takers_premium_counts_for_another_start() {
    let ctx = node();
    let (maker_coin, taker_coin) = (utxo_coin(&ctx, "M"), utxo_coin(&ctx, "T"));
    let (mut sm, _) = taker_machine(&ctx, &maker_coin, &taker_coin, vec![taker_initialized(SEND_FEE)]);
    sm.on_event(&taker_initialized(SEND_FEE));
    let another_start = Uuid::new_v4();
    assert!(
        super::get_locked_amount_by_other_swaps(&ctx, &another_start, "T") == taker_volume_entry() + num(SEND_FEE),
        "another start does not count the running taker's premium"
    );
    assert!(
        super::get_locked_amount_by_other_swaps(&ctx, &sm.uuid, "T") == MmNumber::from(0),
        "the swap's own check counts its own entries"
    );
    sm.clean_up_context();
}

/// T33 bullet 2: resuming at each event of the R63 window re-creates the same amount as the live initialisation
/// event reserved. No dex-fee value is persisted: it is computed again from the swap's own inputs.
#[test]
fn t33_taker_resume_in_the_window_recreates_the_same_dex_fee() {
    let live = {
        let ctx = node();
        let (maker_coin, taker_coin) = (utxo_coin(&ctx, "M"), utxo_coin(&ctx, "T"));
        let (mut sm, _) = taker_machine(&ctx, &maker_coin, &taker_coin, vec![taker_initialized("0")]);
        sm.on_event(&taker_initialized("0"));
        let total = get_locked_amount(&ctx, "T");
        sm.clean_up_context();
        total
    };
    assert_eq!(live, taker_volume_entry());
    for last in [taker_initialized("0"), taker_negotiated()] {
        let ctx = node();
        let (maker_coin, taker_coin) = (utxo_coin(&ctx, "M"), utxo_coin(&ctx, "T"));
        let (mut sm, resumed_at) = taker_machine(&ctx, &maker_coin, &taker_coin, taker_log_up_to(&last, "0"));
        sm.on_kickstart_event(resumed_at.clone());
        assert_eq!(get_locked_amount(&ctx, "T"), live, "resumed at {resumed_at:?}");
        sm.clean_up_context();
    }
}

/// On netid 8762 a version-two pair with KMD on either side pays the version-one dex fee: Reloaded does not apply the
/// version-two ticker exemption of ch.16 R12B. The entry is the taker volume, the total dex-fee spend at the
/// discounted KMD rate and the premium. With KMD as the taker coin the fee has a burn part; its total spend is the same
/// total.
#[test]
fn t33_taker_kmd_pair_reserves_the_volume_the_kmd_dex_fee_and_the_premium() {
    let locked = |maker_ticker: &str, taker_ticker: &str| {
        let ctx = node();
        let (maker_coin, taker_coin) = (utxo_coin(&ctx, maker_ticker), utxo_coin(&ctx, taker_ticker));
        let (mut sm, _) = taker_machine(&ctx, &maker_coin, &taker_coin, vec![taker_initialized("0")]);
        sm.on_event(&taker_initialized("0"));
        let total = get_locked_amount(&ctx, taker_ticker);
        sm.clean_up_context();
        total
    };
    let expected = num(TAKER_VOLUME) + num(TAKER_VOLUME) * MmNumber::from((9, 7770)) + num(TAKER_PREMIUM);
    assert!(
        locked("KMD", "T") == expected,
        "a KMD maker coin must reserve the volume, the KMD dex fee and the premium"
    );
    assert!(
        locked("M", "KMD") == expected,
        "a KMD taker coin must reserve the volume, the KMD dex fee and the premium"
    );
}

/// The status note after R58, item 5: a dex fee that cannot be computed when the entry is re-created on resume
/// leaves the entry at the taker volume plus the premium; the entry is not skipped, and the send fee is still there.
#[test]
fn t33_taker_dex_fee_unavailable_on_resume_reserves_the_volume_and_the_premium() {
    let ctx = node_on(7777);
    let (maker_coin, taker_coin) = (utxo_coin(&ctx, "M"), utxo_coin(&ctx, "T"));
    let (mut sm, resumed_at) = taker_machine(
        &ctx,
        &maker_coin,
        &taker_coin,
        taker_log_up_to(&taker_negotiated(), SEND_FEE),
    );
    sm.on_kickstart_event(resumed_at);
    assert_eq!(
        get_locked_amount(&ctx, "T"),
        num(TAKER_VOLUME) + num(TAKER_PREMIUM) + num(SEND_FEE)
    );
    sm.clean_up_context();
}

/// T33 bullet 4: the balance check at initialisation refuses a balance that covers the volume, the premium and the
/// send fee but not the dex fee, and accepts one that covers all four. The status note after R58, item 6: a dex fee
/// that cannot be computed is an error, which the check turns into an abort before the initialisation event.
///
/// The check runs in `Initialize::on_changed` after the coins were asked for their block and fees, which the test
/// coins cannot answer; this test drives the amount the machine gives the check, and the check itself over a
/// `TestCoin` taker coin whose balance is mocked. The check adds the send fee in the coin that pays it, here the
/// taker coin.
#[test]
fn t33_taker_balance_check_requires_the_dex_fee() {
    use super::check_balance::check_balance_for_v2_swap_start;
    use coins::{CoinBalance, TestCoin, TradeFee};
    use mocktopus::mocking::{MockResult, Mockable};

    let ctx = node();
    let (maker_coin, taker_coin) = (utxo_coin(&ctx, "M"), utxo_coin(&ctx, "T"));
    let (sm, _) = taker_machine(&ctx, &maker_coin, &taker_coin, vec![taker_initialized(SEND_FEE)]);
    let required = sm.taker_start_required_amount().unwrap();
    assert_eq!(required, num(TAKER_VOLUME) + taker_dex_fee() + num(TAKER_PREMIUM));

    let send_fee = TradeFee {
        coin: "T".to_owned(),
        amount: num(SEND_FEE),
        paid_from_trading_vol: false,
    };
    let spend_fee = TradeFee {
        coin: "M".to_owned(),
        amount: num(HEADROOM),
        paid_from_trading_vol: true,
    };
    let without_dex_fee = num(TAKER_VOLUME) + num(TAKER_PREMIUM) + num(SEND_FEE);
    let all_four = num(TAKER_VOLUME) + taker_dex_fee() + num(TAKER_PREMIUM) + num(SEND_FEE);
    for (balance, accepted) in [(without_dex_fee, false), (all_four, true)] {
        let spendable = balance.to_decimal();
        <TestCoin as coins::MarketCoinOps>::my_balance.mock_safe(move |_| {
            MockResult::Return(Box::new(futures01::future::ok(CoinBalance::new(spendable.clone()))))
        });
        let result = block_on(check_balance_for_v2_swap_start(
            &ctx,
            &sm.uuid,
            &TestCoin::new("T"),
            required.clone(),
            send_fee.clone(),
            &TestCoin::new("M"),
            spend_fee.clone(),
        ));
        assert_eq!(result.is_ok(), accepted, "a balance of {balance:?}");
    }

    let ctx = node_on(7777);
    let (maker_coin, taker_coin) = (utxo_coin(&ctx, "M"), utxo_coin(&ctx, "T"));
    let (sm, _) = taker_machine(&ctx, &maker_coin, &taker_coin, vec![taker_initialized(SEND_FEE)]);
    assert!(sm.taker_start_required_amount().is_err());
}
