//! The tests of the wait for a recorded refund (CRD ch.51, status note of 2026-12-22 after R117), shared by the maker
//! and the taker side. Each side expands [`recorded_refund_wait_cases`] inside a module that gives these items:
//!
//! - `refund_ready()`, `refund_found()`, `claim_ready()`: a swap on a node of its own whose recovery reaches its
//!   refund, finds its payment refunded, or reaches its claim, and the directory of its record;
//! - `mock_sends(refunds, claims)`: the sends of the stub coin count into the two counters;
//! - `run(swap, held, recorded)` and `preview(swap, held)`: one recorded attempt, and the recovery preview, with the
//!   recorded refunds `held` that hold a refund back;
//! - `entries(swap)`: the record of the swap.

/// The stub coin holds back the recorded transactions of `blocks` (their bytes and the time in milliseconds), while the
/// time `now_ms` it is asked at is before that time, as the coin of the TRON family does.
macro_rules! mock_recorded_refund_blocks {
    ($blocks:expr) => {{
        thread_local! {
            static BLOCKS: std::cell::RefCell<Vec<(Vec<u8>, u64)>> = const { std::cell::RefCell::new(Vec::new()) };
        }
        BLOCKS.with(|blocks| *blocks.borrow_mut() = $blocks);
        TestCoin::recorded_refund_blocks_until_ms.mock_safe(|_, tx_hex, now_ms| {
            MockResult::Return(BLOCKS.with(|blocks| {
                blocks
                    .borrow()
                    .iter()
                    .find(|(bytes, _)| bytes.as_slice() == tx_hex)
                    .map(|(_, until_ms)| *until_ms)
                    .filter(|until_ms| *until_ms > now_ms)
            }))
        });
    }};
}

macro_rules! recorded_refund_wait_cases {
    () => {
        /// A recorded refund of the own payment on the stub coin, with the bytes `hex` and the hash `hash`.
        fn refund_record(hex: &[u8], hash: &[u8]) -> RecordedTx {
            RecordedTx {
                action: RecoveredSwapAction::RefundedMyPayment,
                coin: "ticker".to_owned(),
                tx_hash: BytesJson::from(hash.to_vec()),
                tx_hex: BytesJson::from(hex.to_vec()),
                refused: false,
            }
        }

        const HEX_A: [u8; 3] = [0xa1, 0xa2, 0xa3];
        const HASH_A: [u8; 2] = [0xaa, 0x01];
        const HEX_B: [u8; 3] = [0xb1, 0xb2, 0xb3];
        const HASH_B: [u8; 2] = [0xbb, 0x02];

        fn in_ms(ms: u64) -> u64 { common::now_ms() + ms }

        fn refusal_text(swap_answer: &Result<RecoveredSwap, String>) -> String {
            swap_answer.as_ref().expect_err("the refund is held back").clone()
        }

        /// (a) A recorded refund that still blocks: the answer is the text of the refusal with the absolute time
        /// and the hash, nothing is asked of the coin, the entry is `none`; a second call merges into that entry.
        #[test]
        fn a_recorded_refund_that_still_blocks_holds_the_refund_back() {
            static REFUNDS: AtomicUsize = AtomicUsize::new(0);
            static CLAIMS: AtomicUsize = AtomicUsize::new(0);
            mock_sends(&REFUNDS, &CLAIMS);
            let until_ms = in_ms(60_000) / 1000 * 1000 + 1;
            mock_recorded_refund_blocks!(vec![(HEX_A.to_vec(), until_ms)]);
            let (swap, dbdir) = refund_ready();
            let held = vec![refund_record(&HEX_A, &HASH_A)];

            let (answer, entries) = run(&swap, held.clone(), Vec::new());
            let text = refusal_text(&answer);
            let expected = format!(
                "Too early to refund again, wait until {}: the refund aa01 on ticker that was signed earlier can \
                 still be mined; nothing was signed",
                until_ms / 1000 + 1
            );
            assert!(text.ends_with(&expected), "{text}");
            assert_eq!(
                REFUNDS.load(AtomicOrdering::SeqCst),
                0,
                "a refund was asked of the coin"
            );
            assert_eq!(entries.len(), 1);
            assert_eq!(entries[0].broadcast, RecoveryBroadcast::None);
            assert_eq!(entries[0].error.as_deref(), Some(text.as_str()));
            assert!(entries[0].action.is_none() && entries[0].tx_hash.is_none() && entries[0].tx_hex.is_none());
            assert_eq!(entries[0].repeats, 1);

            let (again, entries) = run(&swap, held, Vec::new());
            assert_eq!(again, answer);
            assert_eq!(entries.len(), 1);
            assert_eq!(entries[0].repeats, 2);
            assert_eq!(REFUNDS.load(AtomicOrdering::SeqCst), 0);
            std::fs::remove_dir_all(dbdir).ok();
        }

        /// (b) The same record after the time: one refund is asked for.
        #[test]
        fn the_same_record_after_the_time_lets_one_refund_through() {
            static REFUNDS: AtomicUsize = AtomicUsize::new(0);
            static CLAIMS: AtomicUsize = AtomicUsize::new(0);
            mock_sends(&REFUNDS, &CLAIMS);
            mock_recorded_refund_blocks!(vec![(HEX_A.to_vec(), common::now_ms() - 1_000)]);
            let (swap, dbdir) = refund_ready();
            let (answer, entries) = run(&swap, vec![refund_record(&HEX_A, &HASH_A)], Vec::new());
            assert!(answer.is_ok(), "{answer:?}");
            assert_eq!(REFUNDS.load(AtomicOrdering::SeqCst), 1);
            assert_eq!(entries.len(), 1);
            assert_eq!(entries[0].action, Some(RecoveredSwapAction::RefundedMyPayment));
            std::fs::remove_dir_all(dbdir).ok();
        }

        /// (d) A claim is not held back by a recorded refund that still blocks: the claim is sent as before.
        #[test]
        fn a_claim_is_sent_while_a_recorded_refund_blocks() {
            static REFUNDS: AtomicUsize = AtomicUsize::new(0);
            static CLAIMS: AtomicUsize = AtomicUsize::new(0);
            mock_sends(&REFUNDS, &CLAIMS);
            mock_recorded_refund_blocks!(vec![(HEX_A.to_vec(), in_ms(60_000))]);
            let (swap, dbdir) = claim_ready();
            let (answer, entries) = run(&swap, vec![refund_record(&HEX_A, &HASH_A)], Vec::new());
            assert!(answer.is_ok(), "{answer:?}");
            assert_eq!(CLAIMS.load(AtomicOrdering::SeqCst), 1);
            assert_eq!(REFUNDS.load(AtomicOrdering::SeqCst), 0);
            assert_eq!(entries[0].action, Some(RecoveredSwapAction::SpentOtherPayment));
            std::fs::remove_dir_all(dbdir).ok();
        }

        /// (e) The recovery preview answers `would_refuse` with the text of the call and writes no entry while a
        /// recorded refund blocks; after the time it answers `would_send`.
        #[test]
        fn the_preview_answers_the_same_text_and_writes_no_entry() {
            static REFUNDS: AtomicUsize = AtomicUsize::new(0);
            static CLAIMS: AtomicUsize = AtomicUsize::new(0);
            mock_sends(&REFUNDS, &CLAIMS);
            let until_ms = in_ms(60_000);
            mock_recorded_refund_blocks!(vec![(HEX_A.to_vec(), until_ms)]);
            let (swap, dbdir) = refund_ready();
            let held = vec![refund_record(&HEX_A, &HASH_A)];

            let (would_send, answer) = preview(&swap, held.clone());
            assert_eq!(would_send, None);
            let text = refusal_text(&answer);
            assert!(text.contains("Too early to refund again, wait until "), "{text}");
            assert!(text.ends_with("nothing was signed"), "{text}");
            let (called, _) = run(&swap, held, Vec::new());
            assert_eq!(refusal_text(&called), text);
            // The call wrote one entry; the preview wrote none.
            assert_eq!(entries(&swap).len(), 1);
            let before = entries(&swap);
            let _ = preview(&swap, vec![refund_record(&HEX_A, &HASH_A)]);
            assert_eq!(entries(&swap), before);

            mock_recorded_refund_blocks!(vec![(HEX_A.to_vec(), common::now_ms() - 1)]);
            let (would_send, _) = preview(&swap, vec![refund_record(&HEX_A, &HASH_A)]);
            assert_eq!(
                would_send,
                Some((RecoveredSwapAction::RefundedMyPayment, "ticker".to_owned()))
            );
            assert_eq!(REFUNDS.load(AtomicOrdering::SeqCst), 0);
            std::fs::remove_dir_all(dbdir).ok();
        }

        /// (f) A payment that is found refunded is answered as without a record, also while the recorded refund
        /// blocks.
        #[test]
        fn a_payment_found_refunded_is_answered_as_before() {
            static REFUNDS: AtomicUsize = AtomicUsize::new(0);
            static CLAIMS: AtomicUsize = AtomicUsize::new(0);
            mock_sends(&REFUNDS, &CLAIMS);
            mock_recorded_refund_blocks!(vec![(HEX_A.to_vec(), in_ms(60_000))]);
            let (swap, dbdir) = refund_found();
            let (without, _) = run(&swap, Vec::new(), Vec::new());
            let (with, _) = run(&swap, vec![refund_record(&HEX_A, &HASH_A)], Vec::new());
            assert_eq!(with, without);
            assert!(
                !refusal_text_or_empty(&with).contains("Too early to refund again"),
                "{with:?}"
            );
            assert_eq!(REFUNDS.load(AtomicOrdering::SeqCst), 0);
            std::fs::remove_dir_all(dbdir).ok();
        }

        fn refusal_text_or_empty(answer: &Result<RecoveredSwap, String>) -> String {
            answer.as_ref().err().cloned().unwrap_or_default()
        }

        /// (g) Recorded bytes the coin cannot read (it answers no time): the refund is sent as without a record.
        #[test]
        fn recorded_bytes_the_coin_cannot_read_do_not_hold_the_refund_back() {
            static REFUNDS: AtomicUsize = AtomicUsize::new(0);
            static CLAIMS: AtomicUsize = AtomicUsize::new(0);
            mock_sends(&REFUNDS, &CLAIMS);
            mock_recorded_refund_blocks!(Vec::new());
            let (swap, dbdir) = refund_ready();
            let (answer, _) = run(
                &swap,
                vec![refund_record(&[0x0a, 0x02, 0x01], &HASH_A)],
                Vec::new(),
            );
            assert!(answer.is_ok(), "{answer:?}");
            assert_eq!(REFUNDS.load(AtomicOrdering::SeqCst), 1);
            std::fs::remove_dir_all(dbdir).ok();
        }

        /// (i) A refund that the coin does not hold back (past its limit) beside a valid one: the valid one still
        /// blocks, and of two valid ones the later time is answered. Alone, the refund past the limit is sent.
        #[test]
        fn one_refund_past_the_limit_does_not_cancel_a_valid_wait() {
            static REFUNDS: AtomicUsize = AtomicUsize::new(0);
            static CLAIMS: AtomicUsize = AtomicUsize::new(0);
            mock_sends(&REFUNDS, &CLAIMS);
            // The coin answers no time for A (past its limit), and a time for B.
            let until_ms = in_ms(30_000);
            mock_recorded_refund_blocks!(vec![(HEX_B.to_vec(), until_ms)]);
            let (swap, dbdir) = refund_ready();
            let both = vec![refund_record(&HEX_A, &HASH_A), refund_record(&HEX_B, &HASH_B)];
            let (answer, _) = run(&swap, both.clone(), Vec::new());
            let text = refusal_text(&answer);
            assert!(text.contains("the refund bb02 on ticker"), "{text}");
            assert_eq!(REFUNDS.load(AtomicOrdering::SeqCst), 0);

            // Two valid ones: the later time wins, whatever the order of the record.
            mock_recorded_refund_blocks!(vec![
                (HEX_A.to_vec(), until_ms + 20_000),
                (HEX_B.to_vec(), until_ms)
            ]);
            for order in [both.clone(), both.iter().rev().cloned().collect()] {
                let (answer, _) = run(&swap, order, Vec::new());
                let text = refusal_text(&answer);
                assert!(text.contains("the refund aa01 on ticker"), "{text}");
                assert!(
                    text.contains(&format!("wait until {}", (until_ms + 20_000).div_ceil(1000))),
                    "{text}"
                );
            }

            // Alone, a refund past the limit is sent.
            mock_recorded_refund_blocks!(Vec::new());
            let (answer, _) = run(&swap, vec![refund_record(&HEX_A, &HASH_A)], Vec::new());
            assert!(answer.is_ok(), "{answer:?}");
            assert_eq!(REFUNDS.load(AtomicOrdering::SeqCst), 1);
            std::fs::remove_dir_all(dbdir).ok();
        }

        /// (j) The time in the text is rounded up from the milliseconds of the coin: a time that is a whole second
        /// is shown as it is, one millisecond more is shown as the next second.
        #[test]
        fn the_time_in_the_text_is_rounded_up() {
            static REFUNDS: AtomicUsize = AtomicUsize::new(0);
            static CLAIMS: AtomicUsize = AtomicUsize::new(0);
            mock_sends(&REFUNDS, &CLAIMS);
            let whole_second = in_ms(60_000) / 1000 * 1000;
            let (swap, dbdir) = refund_ready();
            for (until_ms, shown) in [
                (whole_second, whole_second / 1000),
                (whole_second + 1, whole_second / 1000 + 1),
                (whole_second + 999, whole_second / 1000 + 1),
            ] {
                mock_recorded_refund_blocks!(vec![(HEX_A.to_vec(), until_ms)]);
                let (answer, _) = run(&swap, vec![refund_record(&HEX_A, &HASH_A)], Vec::new());
                let text = refusal_text(&answer);
                assert!(
                    text.contains(&format!("wait until {shown}:")),
                    "{until_ms}: {text}"
                );
                // A call at the second that is shown is at or after the time the coin gave.
                assert!(shown * 1000 >= until_ms);
            }
            std::fs::remove_dir_all(dbdir).ok();
        }
    };
}
