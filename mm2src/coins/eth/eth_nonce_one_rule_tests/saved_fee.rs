//! The taker fee of an EVM coin that is saved before its broadcast (CRD ch.51 R27; `eth_saved_fee.rs`), for the
//! platform coin and for a token, over the stub nodes of the parent module. The failover provider of the coin answers
//! what became of the saved transaction ([`Fate`]); the waits of a send run on a stepped clock.

use super::*;
use crate::eth::eth_saved_fee::*;
use crate::saved_fee::SaveSignedFee;
use crate::utxo::SIGNED_FEE_NOT_SAVED;
use crate::{FailedBroadcastKind, SwapOps};

/// The nonce of the fee.
const N: u64 = 5;

const URLS: [&str; 2] = ["http://n1.test", "http://n2.test"];

/// The platform coin, and a token of it.
#[derive(Clone, Copy)]
enum Kind {
    Coin,
    Token,
}

const KINDS: [Kind; 2] = [Kind::Coin, Kind::Token];

/// A coin over two stub nodes that report the nonce `count` as the next one and accept every broadcast.
struct Fixture {
    nodes: Nodes,
    ctx: MmArc,
    coin: EthCoin,
    coins_ctx: Arc<CoinsContext>,
    _clock: Arc<SteppedClock>,
}

impl Fixture {
    fn reporting(kind: Kind, counts: [u64; 2]) -> Fixture {
        let coin_type = match kind {
            Kind::Coin => EthCoinType::Eth,
            Kind::Token => EthCoinType::Erc20 {
                platform: "ETH".to_owned(),
                token_addr: Address::from_slice(&[0xab; 20]),
            },
        };
        let specs = URLS.iter().zip(counts).map(|(url, count)| node(url, &[count]));
        let nodes = Nodes::new(specs.collect());
        let (ctx, coin) = coin_over(coin_type, &nodes);
        let (coins_ctx, _clock) = stepped(&ctx);
        Fixture {
            nodes,
            ctx,
            coin,
            coins_ctx,
            _clock,
        }
    }

    fn new(kind: Kind) -> Fixture { Fixture::reporting(kind, [N; 2]) }

    /// The coin after a restart, with the fee `saved` in the record of the swap: the failover provider shows `fate`
    /// of it, and the nodes know it.
    fn after_restart(kind: Kind, saved: &[u8], fate: Fate) -> Fixture {
        let fx = Fixture::new(kind);
        fx.shows(saved, fate);
        fx
    }

    fn shows(&self, saved: &[u8], fate: Fate) {
        let tx = signed_eth_tx_from_bytes(saved).unwrap();
        self.nodes.known.lock().unwrap().insert(tx.tx_hash(), tx);
        *self.nodes.fate.lock().unwrap() = Some(fate);
    }

    fn send(&self, save: SaveSignedFee) -> Result<TransactionEnum, TransactionErr> {
        block_on(self.coin.send_taker_fee_saved_first(&fee(), fee_addr(), &[], save))
            .expect("the coin supports the saved fee")
    }

    fn broadcast_saved(&self, bytes: &[u8]) -> Result<TransactionEnum, TransactionErr> {
        block_on(self.coin.broadcast_saved_taker_fee(bytes)).expect("the coin supports the saved fee")
    }

    /// The hashes of the transactions a node accepted or a test gave to the nodes.
    fn known(&self) -> Vec<H256> { self.nodes.known.lock().unwrap().keys().copied().collect() }

    fn recorded(&self) -> Option<(U256, H256)> { recorded_tx(&self.coins_ctx, &self.coin) }

    fn refuses(&self) { self.nodes.accepting.store(false, AtomicOrdering::SeqCst); }
}

fn fee() -> DexFee { DexFee::Standard("0.001".parse::<BigDecimal>().unwrap().into()) }

fn fee_addr() -> &'static [u8] {
    mm2_net_config::net_config_or_panic(mm2_net_config::SUPPORTED_NETIDS[0]).dex_fee_addr_raw_pubkey()
}

fn hash_of(bytes: &[u8]) -> H256 { signed_eth_tx_from_bytes(bytes).unwrap().tx_hash() }

/// What the save of a test saw: the bytes of each call, and how many transactions the nodes had received then.
#[derive(Default)]
struct SaveLog {
    saved: Vec<Vec<u8>>,
    broadcasts_before: Vec<usize>,
}

/// A save that notes every call; it fails when `fails` is set.
fn noting_save(nodes: &Nodes, fails: bool) -> (SaveSignedFee, Arc<Mutex<SaveLog>>) {
    let log: Arc<Mutex<SaveLog>> = Arc::default();
    let (sent, noted) = (nodes.sent.clone(), log.clone());
    let save: SaveSignedFee = Arc::new(move |bytes: Vec<u8>| {
        let mut log = noted.lock().unwrap();
        log.saved.push(bytes);
        log.broadcasts_before.push(sent.lock().unwrap().len());
        Box::pin(futures::future::ready(if fails {
            Err("the record could not be written".to_owned())
        } else {
            Ok(())
        }))
    });
    (save, log)
}

/// Counts the transactions that are signed from now on in this test.
fn count_signatures() -> Arc<AtomicUsize> {
    let signed = Arc::new(AtomicUsize::new(0));
    let count = signed.clone();
    EthCoinImpl::sign_tx_for_send.mock_safe(move |coin, tx| {
        count.fetch_add(1, AtomicOrdering::SeqCst);
        MockResult::Continue((coin, tx))
    });
    signed
}

/// The signed fee of a coin of `kind` that a fee step saved before the restart of the node.
fn fee_signed_before_the_restart(kind: Kind) -> Vec<u8> {
    let fx = Fixture::new(kind);
    let (save, _) = noting_save(&fx.nodes, false);
    fx.send(save).expect("the fee was not sent").tx_hex()
}

/// Runs `check` for the platform coin and for the token, with the bytes of a saved fee, and asserts that nothing is
/// signed in it.
fn with_a_saved_fee(check: impl Fn(Kind, &[u8])) {
    for kind in KINDS {
        let saved = fee_signed_before_the_restart(kind);
        let signed = count_signatures();
        check(kind, &saved);
        assert_eq!(signed.load(AtomicOrdering::SeqCst), 0, "a second fee was signed");
        EthCoinImpl::sign_tx_for_send.clear_mock();
    }
}

fn plain_text(err: TransactionErr) -> String {
    match err {
        TransactionErr::Plain(text) => text,
        _ => panic!("expected a plain error"),
    }
}

/// The text of an error that keeps the transaction of `saved`, and how the nodes answered when it says so.
fn kept_error(err: TransactionErr, saved: &[u8]) -> (String, Option<FailedBroadcastKind>) {
    let kept = err.get_tx().expect("the error keeps no transaction");
    assert_eq!(kept.tx_hex(), saved, "the error keeps another transaction");
    let text = err.get_plain_text_format();
    assert!(!text.contains(&hex::encode(saved)), "the text carries the signed fee");
    (text, err.failed_broadcast_kind())
}

/// The fee is signed, saved, and only then broadcast: the saved bytes are the broadcast bytes, and they pay the fee
/// address as [`SwapOps::send_taker_fee`] does.
#[test]
fn the_signed_fee_is_saved_before_it_is_broadcast() {
    for kind in KINDS {
        let fx = Fixture::new(kind);
        let signed = count_signatures();
        let (save, log) = noting_save(&fx.nodes, false);

        let sent = fx.send(save).expect("the fee was not sent").tx_hex();

        assert_eq!(signed.load(AtomicOrdering::SeqCst), 1, "not exactly one signature");
        let log = log.lock().unwrap();
        assert_eq!(
            log.broadcasts_before,
            vec![0],
            "the save did not come before every broadcast"
        );
        assert_eq!(log.saved, vec![sent.clone()]);
        assert_eq!(fx.known(), vec![hash_of(&sent)], "a node accepted other bytes");
        assert_eq!(fx.recorded(), Some((tx_count(N), hash_of(&sent))));

        let as_before = Fixture::new(kind);
        let unsaved = as_before.coin.send_taker_fee(&fee(), fee_addr(), &[]).wait();
        assert_eq!(
            unsaved.expect("the fee was not sent").tx_hex(),
            sent,
            "the two sends of a fee differ"
        );
        EthCoinImpl::sign_tx_for_send.clear_mock();
    }
}

/// A save that fails: no node is sent the fee, its nonce is not recorded, and the plain error says why.
#[test]
fn a_fee_that_is_not_saved_is_not_broadcast() {
    for kind in KINDS {
        let fx = Fixture::new(kind);
        let (save, log) = noting_save(&fx.nodes, true);

        let err = fx.send(save).expect_err("a fee that was not saved counts as sent");

        assert!(
            plain_text(err).contains(SIGNED_FEE_NOT_SAVED),
            "the error does not say that the fee was not saved"
        );
        assert_eq!(log.lock().unwrap().saved.len(), 1);
        assert_eq!(fx.nodes.take_sent(), vec![], "a node was sent a fee that was not saved");
        assert_eq!(fx.recorded(), None, "the nonce of a fee that was not sent was recorded");
    }
}

/// A saved fee that waits or is mined is sent: no node gets it once more. While it waits its nonce is recorded, so
/// that the next send does not take it, and the look for it starts.
#[test]
fn a_saved_fee_that_a_node_holds_is_not_broadcast_again() {
    with_a_saved_fee(|kind, saved| {
        let recorded = Some((tx_count(N), hash_of(saved)));
        for (fate, recorded, looks) in [(Fate::Waits, recorded, 1), (Fate::Mined(true), None, 0)] {
            let fx = Fixture::after_restart(kind, saved, fate);
            let sent = fx.broadcast_saved(saved).expect("a fee that a node holds is not sent");
            assert_eq!(sent.tx_hex(), saved);
            assert_eq!(fx.nodes.take_sent(), vec![], "a node was sent the fee again");
            assert_eq!(fx.recorded(), recorded);
            assert_eq!(fx.coin.kept_send_looks.kept(), looks, "the looks that were started");
        }
    });
}

/// A saved fee that no node returns and whose nonce is free is broadcast once, as it is, and the next send of the
/// address takes the next nonce.
#[test]
fn a_saved_fee_whose_nonce_is_free_is_broadcast_as_it_is() {
    with_a_saved_fee(|kind, saved| {
        let fx = Fixture::after_restart(kind, saved, Fate::NotReturned(N));

        let sent = fx.broadcast_saved(saved).expect("the fee was not sent");

        assert_eq!(sent.tx_hex(), saved);
        let nodes_asked = fx.nodes.take_sent();
        assert!(
            !nodes_asked.is_empty() && nodes_asked.len() <= URLS.len(),
            "the fee was not broadcast exactly once"
        );
        assert_eq!(fx.known(), vec![hash_of(saved)], "a node was sent other bytes");
        assert_eq!(fx.recorded(), Some((tx_count(N), hash_of(saved))));
        assert_eq!(
            fx.coin.kept_send_looks.kept(),
            1,
            "the look for the fee was not started"
        );
    });

    // The next send of the same coin. It signs, so it is not part of the check above.
    for kind in KINDS {
        let saved = fee_signed_before_the_restart(kind);
        for fate in [Fate::NotReturned(N), Fate::Waits] {
            let fx = Fixture::after_restart(kind, &saved, fate);
            fx.broadcast_saved(&saved).expect("the fee was not sent");
            fx.nodes.show(&[Shows::Pending; 2]);
            let next = send(&fx.ctx, &fx.coin).expect("the next send fails");
            assert_eq!(next.nonce, tx_count(N + 1), "the next send took another nonce");
        }
    }
}

/// The nonce of the saved fee was used by another transaction, or the fee is mined as failed: it can never pay, the
/// error is a plain one, and nothing is broadcast.
#[test]
fn a_saved_fee_that_can_never_pay_is_a_plain_error() {
    with_a_saved_fee(|kind, saved| {
        for (fate, text) in [
            (Fate::NotReturned(N + 1), SAVED_FEE_GONE),
            (Fate::Mined(false), SAVED_FEE_MINED_FAILED),
        ] {
            let fx = Fixture::after_restart(kind, saved, fate);
            let err = fx.broadcast_saved(saved).expect_err("a fee that can never pay is sent");
            assert_eq!(plain_text(err), text);
            assert_eq!(fx.nodes.take_sent(), vec![], "a node was sent the fee");
            assert_eq!(fx.recorded(), None);
            assert_eq!(fx.coin.kept_send_looks.kept(), 0, "a look was started");
        }
    });
}

/// The broadcast of the saved fee that no node takes: the error keeps the fee and says how the nodes answered. Every
/// node refuses it as too low in the first case, and answers an internal error in the second one.
#[test]
fn a_saved_fee_that_no_node_takes_is_an_error_that_keeps_it() {
    with_a_saved_fee(|kind, saved| {
        for (internal_errors, answered) in [
            (false, FailedBroadcastKind::EveryNodeRefused),
            (true, FailedBroadcastKind::NotEveryNodeAnswered),
        ] {
            let fx = Fixture::after_restart(kind, saved, Fate::NotReturned(N));
            fx.refuses();
            let answer = &fx.nodes.internal_errors;
            answer.store(internal_errors, AtomicOrdering::SeqCst);

            let err = fx.broadcast_saved(saved).expect_err("a fee that no node took is sent");

            assert!(matches!(err, TransactionErr::BroadcastFailed { .. }));
            assert_eq!(kept_error(err, saved), (answered.phrase().to_owned(), Some(answered)));
            assert_eq!(
                fx.nodes.take_sent().len(),
                URLS.len(),
                "not every node was sent the fee"
            );
            assert_eq!(fx.recorded(), None, "the nonce of a refused fee was recorded");
            assert_eq!(fx.coin.kept_send_looks.kept(), 0, "a look was started");
        }
    });
}

/// The fee is not broadcast although no node returns it and its nonce read as unused: both hosts report a later
/// nonce, or one of them does. A read that fails decides nothing either. Each error keeps the fee.
#[test]
fn a_saved_fee_that_may_not_be_broadcast_is_an_error_that_keeps_it() {
    with_a_saved_fee(|kind, saved| {
        for (counts, fate, text) in [
            ([N + 1; 2], Fate::NotReturned(N), SAVED_FEE_NONCE_TAKEN),
            ([N + 1, N], Fate::NotReturned(N), SAVED_FEE_NOT_BROADCAST),
            ([N; 2], Fate::Fails, SAVED_FEE_STATE_NOT_READ),
        ] {
            let fx = Fixture::reporting(kind, counts);
            fx.shows(saved, fate);
            let err = fx
                .broadcast_saved(saved)
                .expect_err("a fee that was not broadcast is sent");
            assert!(matches!(err, TransactionErr::TxRecoverable(..)));
            assert_eq!(kept_error(err, saved), (text.to_owned(), None));
            assert_eq!(fx.nodes.take_sent(), vec![], "a node was sent the fee");
            assert_eq!(fx.recorded(), None);
        }
    });
}

/// Bytes that are no transaction, and a transaction that another address signed: a plain error without the bytes, no
/// node is asked for anything, and nothing is broadcast.
#[test]
fn bytes_that_are_not_a_fee_of_the_address_are_refused() {
    for kind in KINDS {
        let fx = Fixture::new(kind);
        for bytes in [
            vec![0xde, 0xad, 0xbe, 0xef, 0x01, 0x02, 0x03],
            raw_tx_of(&another_key()),
        ] {
            let err = fx
                .broadcast_saved(&bytes)
                .expect_err("bytes of another origin are sent");
            let text = plain_text(err);
            assert_eq!(text, SAVED_FEE_NOT_OWN);
            assert!(
                !text.contains(&hex::encode(&bytes)),
                "the text of the error carries the bytes"
            );
        }
        assert_eq!(fx.nodes.take_sent(), vec![], "a node was sent the bytes");
        assert!(
            fx.nodes.asked().is_empty() && fx.nodes.take_tx_asked().is_empty(),
            "a node was asked about the bytes"
        );
    }
}

/// A coin of the TRON family supports neither call: it answers `None`, asks no node, and calls no save.
#[test]
fn the_tron_family_does_not_support_the_saved_fee() {
    let saved = fee_signed_before_the_restart(Kind::Coin);
    let tron_family = [EthCoinType::Tron, EthCoinType::Trc20 {
        platform: "TRX".to_owned(),
        token_addr: Address::from_slice(&[0xab; 20]),
    }];
    for coin_type in tron_family {
        let mut fx = Fixture::new(Kind::Coin);
        Arc::get_mut(&mut fx.coin.0)
            .expect("the coin is not shared yet")
            .coin_type = coin_type;
        let (save, log) = noting_save(&fx.nodes, false);
        let sent = block_on(fx.coin.send_taker_fee_saved_first(&fee(), fee_addr(), &[], save));
        assert!(sent.is_none(), "a coin of the TRON family saves its fee first");
        let sent = block_on(fx.coin.broadcast_saved_taker_fee(&saved));
        assert!(sent.is_none(), "a coin of the TRON family broadcasts a saved fee");
        assert!(log.lock().unwrap().saved.is_empty(), "the save was called");
        assert!(
            fx.nodes.asked().is_empty() && fx.nodes.take_sent().is_empty(),
            "a node was asked"
        );
    }
}
