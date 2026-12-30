//! CRD ch.51 R27 for the shielded coin in Light mode: the taker's DEX fee is built and signed once, handed to the
//! swap's save, and broadcast only once it is saved; a fee step that runs again broadcasts the saved bytes, signs
//! nothing, writes the three records of an accepted send and waits for the fee to be mined.
//!
//! The harness is the one of the parent module: a real `ZCoin` over a real `zcash_client_sqlite` wallet database
//! and the scripted lightwalletd transport. The tests make real Sapling proofs, so they need the Sapling parameter
//! files and say so where those are absent.

use super::*;
use crate::saved_fee::SaveSignedFee;
use crate::z_coin::z_htlc::{z_broadcast_saved_dex_fee, z_send_dex_fee_saved_first};

const SWAP_UUID: &[u8] = b"swap-uuid";

/// What the save of a test saw: the bytes of each call, and how many broadcasts the backend had been handed when
/// it was called.
#[derive(Default)]
struct SaveLog {
    saved: Vec<Vec<u8>>,
    broadcasts_before: Vec<usize>,
}

/// A save that notes every call; it fails when `fails` is set.
fn noting_save(fixture: &LightCoinFixture, fails: bool) -> (SaveSignedFee, Arc<parking_lot::Mutex<SaveLog>>) {
    let log = Arc::new(parking_lot::Mutex::new(SaveLog::default()));
    let (transport, noted) = (fixture.transport.clone(), log.clone());
    let save: SaveSignedFee = Arc::new(move |bytes: Vec<u8>| {
        let mut log = noted.lock();
        log.saved.push(bytes);
        log.broadcasts_before.push(transport.sent.lock().len());
        Box::pin(futures::future::ready(if fails {
            Err("the record could not be written".to_owned())
        } else {
            Ok(())
        }))
    });
    (save, log)
}

impl LightCoinFixture {
    /// Every endpoint shows no transaction asked for by id until it accepts a broadcast, and from then on shows
    /// it mined at height 12.
    fn shows_a_transaction_only_once_sent(&self) {
        for script in self.transport.scripts.lock().values_mut() {
            script.transaction = Some(Err(EndpointError::NotFound("transaction not found".to_owned())));
            script.transaction_after_send = Some(Ok(RawTx {
                data: Vec::new(),
                height: Some(12),
            }));
        }
    }

    /// The distinct transactions the backend was handed, each once, in the order of their first broadcast; an
    /// endpoint that refuses a broadcast has it tried on the next one, so one broadcast may reach both.
    fn distinct_broadcasts(&self) -> Vec<Vec<u8>> {
        let mut distinct: Vec<Vec<u8>> = Vec::new();
        for bytes in self.transport.sent.lock().iter() {
            if !distinct.contains(bytes) {
                distinct.push(bytes.clone());
            }
        }
        distinct
    }

    async fn send_fee_saved_first(&self, save: SaveSignedFee) -> Result<ZTransaction, MmError<SendOutputsErr>> {
        z_send_dex_fee_saved_first(&self.coin, "0.01".parse().unwrap(), SWAP_UUID, save).await
    }

    /// Whether the three records of an accepted send hold `tx`: its addresses, the kept own send and the wallet
    /// database's record of the note it spends.
    fn records_hold(&self, tx: &ZTransaction) -> (bool, bool, bool) {
        let addresses = self
            .history()
            .recorded_addresses_for_test()
            .contains_key(&tx.txid().as_ref().to_vec());
        let mut raw = Vec::new();
        tx.write(&mut raw).unwrap();
        let kept = !self
            .history()
            .kept_own_sends_containing_in_any_store(&raw)
            .unwrap()
            .is_empty();
        let wallet_db = self.recorded_spend(tx) == NOTE_VALUE && self.in_flight().contains(tx.txid().as_ref());
        (addresses, kept, wallet_db)
    }
}

/// The signed fee is handed to the save before the broadcast, and the bytes broadcast are the bytes saved.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_signed_fee_is_saved_before_it_is_broadcast() {
    let Some(fixture) = LightCoinFixture::new() else { return };
    let (save, log) = noting_save(&fixture, false);

    let tx = fixture.send_fee_saved_first(save).await.expect("the fee is sent");

    let log = log.lock();
    assert_eq!(log.broadcasts_before, vec![0], "the save came before any broadcast");
    assert_eq!(log.saved, vec![fixture.transport.sent.lock()[0].clone()]);
    assert_eq!(fixture.broadcast_tx(0).txid(), tx.txid());
    assert_eq!(fixture.records_hold(&tx), (true, true, true));
}

/// A save that fails broadcasts nothing and records nothing: the selected note stays free.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_fee_that_is_not_saved_is_not_broadcast() {
    let Some(fixture) = LightCoinFixture::new() else { return };
    let (save, log) = noting_save(&fixture, true);

    let err = fixture.send_fee_saved_first(save).await.expect_err("the save failed");

    assert!(
        matches!(err.get_inner(), SendOutputsErr::SignedFeeNotSaved(_)),
        "{err:?}"
    );
    assert_eq!(log.lock().saved.len(), 1);
    assert_eq!(fixture.broadcasts(), 0, "nothing was broadcast");
    assert!(fixture.in_flight().is_empty(), "nothing was recorded");
    assert_eq!(fixture.wallet_balance(), NOTE_VALUE);
}

/// The first broadcast: an answer that the node already has the transaction counts as sent.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_already_known_answer_to_the_first_broadcast_counts_as_sent() {
    let Some(fixture) = LightCoinFixture::new() else { return };
    fixture.script_send(Err(EndpointError::Rejected {
        code: -27,
        message: "transaction already in block chain".to_owned(),
    }));
    // The chain has mined the transaction the node already knows.
    for script in fixture.transport.scripts.lock().values_mut() {
        script.tip_floor = Some(12);
    }
    let (save, _) = noting_save(&fixture, false);

    let tx = fixture.send_fee_saved_first(save).await.expect("counted as sent");

    assert_eq!(fixture.distinct_broadcasts().len(), 1);
    assert_eq!(fixture.records_hold(&tx), (true, true, true));
}

/// A fee step that runs again, after a run whose broadcast did not reach the chain, broadcasts the saved bytes:
/// nothing is signed, the three records are written, and the fee is waited for to be mined.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_fee_step_that_runs_again_broadcasts_the_saved_fee_records_it_and_waits() {
    let Some(fixture) = LightCoinFixture::new() else { return };
    fixture.shows_a_transaction_only_once_sent();
    fixture.script_send(Err(EndpointError::Service("connection reset".to_owned())));
    let (save, log) = noting_save(&fixture, false);
    let err = fixture
        .send_fee_saved_first(save)
        .await
        .expect_err("the broadcast failed");
    assert!(matches!(err.get_inner(), SendOutputsErr::SavedFeeNotSent(_)), "{err:?}");
    let saved = log.lock().saved[0].clone();
    assert!(fixture.in_flight().is_empty(), "the failed broadcast recorded nothing");

    // Accepted now, the fee waits in the memory pool until a block mines it, about two seconds later.
    fixture.script_send(Ok(None));
    for script in fixture.transport.scripts.lock().values_mut() {
        script.transaction_after_send = Some(Ok(RawTx {
            data: Vec::new(),
            height: None,
        }));
    }
    let transport = fixture.transport.clone();
    let mined = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_secs(2)).await;
        for script in transport.scripts.lock().values_mut() {
            script.transaction = Some(Ok(RawTx {
                data: Vec::new(),
                height: Some(12),
            }));
        }
    });
    let started = Instant::now();
    let before = fixture.broadcasts();

    let tx = z_broadcast_saved_dex_fee(&fixture.coin, &saved)
        .await
        .expect("the saved fee is sent");

    assert!(
        started.elapsed() >= Duration::from_secs(2),
        "it returned once the fee was mined"
    );
    mined.await.unwrap();
    assert!(fixture.broadcasts() > before, "the saved fee was broadcast again");
    assert_eq!(
        fixture.distinct_broadcasts(),
        vec![saved],
        "the saved bytes, as they are"
    );
    assert_eq!(log.lock().saved.len(), 1, "nothing more was signed");
    assert_eq!(fixture.records_hold(&tx), (true, true, true));
}

/// A fee step that runs again finds the saved fee on the chain: nothing is broadcast, and the records are written.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_saved_fee_the_chain_shows_is_not_broadcast_again() {
    let Some(fixture) = LightCoinFixture::new() else { return };
    fixture.shows_a_transaction_only_once_sent();
    fixture.script_send(Err(EndpointError::Service("connection reset".to_owned())));
    let (save, log) = noting_save(&fixture, false);
    fixture
        .send_fee_saved_first(save)
        .await
        .expect_err("the broadcast failed");
    let saved = log.lock().saved[0].clone();
    // The chain has the fee after all.
    for script in fixture.transport.scripts.lock().values_mut() {
        script.transaction = Some(Ok(RawTx {
            data: saved.clone(),
            height: Some(12),
        }));
        script.tip_floor = Some(12);
    }

    let before = fixture.broadcasts();

    let tx = z_broadcast_saved_dex_fee(&fixture.coin, &saved)
        .await
        .expect("the saved fee is on the chain");

    assert_eq!(fixture.broadcasts(), before, "nothing more was broadcast");
    assert_eq!(fixture.records_hold(&tx), (true, true, true));
}

/// A fee step that runs again: after a broadcast error the backend is asked once more, and a fee it then shows
/// counts as sent.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_saved_fee_whose_broadcast_fails_but_is_then_shown_counts_as_sent() {
    let Some(fixture) = LightCoinFixture::new() else { return };
    fixture.shows_a_transaction_only_once_sent();
    fixture.script_send(Err(EndpointError::Service("connection reset".to_owned())));
    let (save, log) = noting_save(&fixture, false);
    fixture
        .send_fee_saved_first(save)
        .await
        .expect_err("the broadcast failed");
    let saved = log.lock().saved[0].clone();
    // The next broadcast reaches the node, but its answer is lost: the node shows the fee afterwards.
    let transport = fixture.transport.clone();
    *fixture.transport.on_send.lock() = Some(Arc::new(move |_: &[u8]| {
        for script in transport.scripts.lock().values_mut() {
            script.transaction = Some(Ok(RawTx {
                data: Vec::new(),
                height: Some(12),
            }));
            script.tip_floor = Some(12);
        }
    }));

    let before = fixture.broadcasts();

    let tx = z_broadcast_saved_dex_fee(&fixture.coin, &saved)
        .await
        .expect("shown after the error");

    assert!(fixture.broadcasts() > before, "the saved fee was broadcast again");
    assert_eq!(fixture.distinct_broadcasts(), vec![saved]);
    assert_eq!(fixture.records_hold(&tx), (true, true, true));
}

/// A saved fee that the chain does not show and that is past its expiry height fails, and nothing is broadcast.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_expired_saved_fee_that_is_not_on_the_chain_fails() {
    let Some(mut fixture) = LightCoinFixture::new() else {
        return;
    };
    fixture.shows_a_transaction_only_once_sent();
    fixture.script_send(Err(EndpointError::Service("connection reset".to_owned())));
    let (save, log) = noting_save(&fixture, false);
    fixture
        .send_fee_saved_first(save)
        .await
        .expect_err("the broadcast failed");
    let saved = log.lock().saved[0].clone();
    let expiry = u32::from(z_tx_read::read_tx(&saved).unwrap().expiry_height());
    fixture.script_send(Ok(None));
    fixture.set_tip(u64::from(expiry) + 5);

    let before = fixture.broadcasts();

    let err = z_broadcast_saved_dex_fee(&fixture.coin, &saved)
        .await
        .expect_err("the saved fee expired");

    assert!(
        matches!(err.get_inner(), SendOutputsErr::SavedFeeExpired { expiry_height, .. } if *expiry_height == expiry),
        "{err:?}"
    );
    assert_eq!(fixture.broadcasts(), before, "nothing more was broadcast");
    assert!(fixture.in_flight().is_empty());
}

/// A saved fee that cannot be broadcast and that the chain does not show is an error, and nothing is recorded.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_saved_fee_that_cannot_be_broadcast_and_is_not_shown_fails() {
    let Some(fixture) = LightCoinFixture::new() else { return };
    fixture.shows_a_transaction_only_once_sent();
    fixture.script_send(Err(EndpointError::Service("connection reset".to_owned())));
    let (save, log) = noting_save(&fixture, false);
    fixture
        .send_fee_saved_first(save)
        .await
        .expect_err("the broadcast failed");
    let saved = log.lock().saved[0].clone();

    let before = fixture.broadcasts();

    let err = z_broadcast_saved_dex_fee(&fixture.coin, &saved)
        .await
        .expect_err("still refused");

    assert!(matches!(err.get_inner(), SendOutputsErr::SavedFeeNotSent(_)), "{err:?}");
    assert!(fixture.broadcasts() > before, "the saved fee was broadcast again");
    assert_eq!(fixture.distinct_broadcasts(), vec![saved]);
    assert!(fixture.in_flight().is_empty());
}

/// A Light-mode coin sends its taker fee through the saved fee.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_light_mode_coin_sends_its_taker_fee_through_the_saved_fee() {
    let Some(fixture) = LightCoinFixture::new() else { return };
    let (save, log) = noting_save(&fixture, false);
    let amount: BigDecimal = "0.01".parse().unwrap();
    let dex_fee = DexFee::Standard(amount.into());

    let sent = fixture
        .coin
        .send_taker_fee_saved_first(&dex_fee, &[], SWAP_UUID, save)
        .await
        .expect("a Light-mode coin supports the saved fee")
        .expect("the fee is sent");
    assert_eq!(log.lock().saved, vec![sent.tx_hex()]);
}
