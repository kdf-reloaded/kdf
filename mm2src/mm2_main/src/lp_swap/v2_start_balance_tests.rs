//! CRD ch.52 R12, R61 and the status note of 2026-12-26 after R5 (item 3.3): the balance check of the first state
//! of a version-two swap, which both roles run through `check_balance_for_v2_swap_start`. Each test drives that
//! check with the arguments of each role: the maker checks its volume and the fee to send its payment in the maker
//! coin and the fee to spend the taker payment in the taker coin; the taker checks its volume with the dex fee and
//! the premium and the fee to send its funding in the taker coin and the fee to spend the maker payment in the maker
//! coin. What the swap needs from one coin is summed, and the fees of a token are owed in its platform coin. The
//! coins are `TestCoin`s whose balances are mocked per ticker.

use super::check_balance::{check_balance_for_v2_swap_start, CheckBalanceError, CheckBalanceResult};
use super::{register_running_swap_for_test, reserve_v2_amount, AtomicSwap, LockedAmount, LockedAmountV2Kind};
use coins::{CoinBalance, MarketCoinOps, TestCoin, TradeFee};
use common::block_on;
use common::mm_number::{BigDecimal, MmNumber};
use mm2_core::mm_ctx::{MmArc, MmCtxBuilder};
use mm2_err_handle::prelude::*;
use mocktopus::mocking::{MockResult, Mockable};
use serde_json::json;
use std::collections::HashMap;
use std::sync::Arc;
use uuid::Uuid;

/// The fee to send the role's own payment and the fee to spend the incoming payment.
const SEND_FEE: &str = "0.001";
const RECEIVE_FEE: &str = "0.002";
/// A reservation of another swap, or of the swap itself.
const RESERVED: &str = "0.0001";

/// The two roles, by what each checks in which coin.
#[derive(Clone, Copy, Debug)]
enum Role {
    Maker,
    Taker,
}

impl Role {
    /// The ticker of the coin the role pays from, and of the coin it receives.
    fn coins(self) -> (&'static str, &'static str) {
        match self {
            Role::Maker => ("M", "T"),
            Role::Taker => ("T", "M"),
        }
    }

    /// What the payment takes from the role's own coin besides the fee to send it: the maker volume, or the taker
    /// volume, the total dex-fee spend and the premium (`taker_start_required_amount`).
    fn amount(self) -> MmNumber {
        match self {
            Role::Maker => MmNumber::from("10"),
            Role::Taker => MmNumber::from("20") + MmNumber::from((20, 777)) + MmNumber::from("0.1"),
        }
    }
}

fn node() -> MmArc {
    MmCtxBuilder::default()
        .with_conf(json!({ "netid": 8762 }))
        .into_mm_arc()
}

fn num(s: &'static str) -> MmNumber { MmNumber::from(s) }

/// A fee of `amount` paid in `coin`; `from_volume` is `paid_from_trading_vol`.
fn fee(coin: &str, amount: &'static str, from_volume: bool) -> TradeFee {
    TradeFee {
        coin: coin.to_owned(),
        amount: num(amount),
        paid_from_trading_vol: from_volume,
    }
}

/// The spendable balance of each coin by its ticker, and the balance of its platform coin. A coin with no entry has
/// none.
fn mock_balances(balances: &[(&str, MmNumber)], base_balances: &[(&str, MmNumber)]) {
    let to_map = |list: &[(&str, MmNumber)]| -> HashMap<String, BigDecimal> {
        list.iter()
            .map(|(ticker, amount)| (ticker.to_string(), amount.to_decimal()))
            .collect()
    };
    let (balances, base_balances) = (to_map(balances), to_map(base_balances));
    <TestCoin as MarketCoinOps>::my_balance.mock_safe(move |coin| {
        let spendable = balances.get(coin.ticker()).cloned().unwrap_or_default();
        MockResult::Return(Box::new(futures01::future::ok(CoinBalance::new(spendable))))
    });
    <TestCoin as MarketCoinOps>::base_coin_balance.mock_safe(move |coin| {
        let balance = base_balances.get(coin.ticker()).cloned().unwrap_or_default();
        MockResult::Return(Box::new(futures01::future::ok(balance)))
    });
}

/// The check of a swap `uuid` of `role` whose payment is sent from `my_coin`, for the fees given.
fn check(
    ctx: &MmArc,
    uuid: &Uuid,
    role: Role,
    my_coin: &str,
    send_fee: TradeFee,
    other_coin: &str,
    receive_fee: TradeFee,
) -> CheckBalanceResult<()> {
    block_on(check_balance_for_v2_swap_start(
        ctx,
        uuid,
        &TestCoin::new(my_coin),
        role.amount(),
        send_fee,
        &TestCoin::new(other_coin),
        receive_fee,
    ))
}

/// The check of `role` over UTXO-like coins: each fee is paid in the coin it concerns; the fee to spend the incoming
/// payment is not taken from the payment when `receive_fee_from_balance`.
fn check_own_coins(ctx: &MmArc, uuid: &Uuid, role: Role, receive_fee_from_balance: bool) -> CheckBalanceResult<()> {
    let (mine, other) = role.coins();
    check(
        ctx,
        uuid,
        role,
        mine,
        fee(mine, SEND_FEE, false),
        other,
        fee(other, RECEIVE_FEE, !receive_fee_from_balance),
    )
}

/// The coin a refused check names, and whether it names it with the base-coin variant, which the check uses for
/// every coin but the role's own.
fn refused_coin(result: CheckBalanceResult<()>) -> (String, bool) {
    match result.map_err(MmError::into_inner) {
        Err(CheckBalanceError::NotSufficientBalance { coin, .. }) => (coin, false),
        Err(CheckBalanceError::NotSufficientBaseCoinBalance { coin, .. }) => (coin, true),
        other => panic!("a refusal for a balance is expected, got {other:?}"),
    }
}

/// A running legacy swap that reserves `amount` of `coin`.
struct LegacySwap {
    uuid: Uuid,
    coin: String,
    amount: MmNumber,
}

impl AtomicSwap for LegacySwap {
    fn locked_amount(&self) -> Vec<LockedAmount> {
        vec![LockedAmount {
            coin: self.coin.clone(),
            amount: self.amount.clone(),
            trade_fee: None,
        }]
    }

    fn uuid(&self) -> &Uuid { &self.uuid }

    fn maker_coin(&self) -> &str { "M" }

    fn taker_coin(&self) -> &str { "T" }
}

/// Problem (a): what another swap reserves in the role's own coin, in the version-two ledger or in the legacy
/// registry, is not available to this swap (R61).
#[test]
fn another_swaps_reservation_in_the_own_coin_is_subtracted() {
    for role in [Role::Maker, Role::Taker] {
        let (mine, _) = role.coins();
        mock_balances(&[(mine, role.amount() + num(SEND_FEE))], &[]);

        let ctx = node();
        let uuid = Uuid::new_v4();
        check_own_coins(&ctx, &uuid, role, false).unwrap_or_else(|e| panic!("{role:?}: the balance is enough: {e}"));

        reserve_v2_amount(&ctx, Uuid::new_v4(), LockedAmountV2Kind::Volume, mine, num(RESERVED));
        assert_eq!(
            refused_coin(check_own_coins(&ctx, &uuid, role, false)),
            (mine.to_owned(), false),
            "{role:?}: a version-two reservation of another swap"
        );

        let ctx = node();
        let legacy = LegacySwap {
            uuid: Uuid::new_v4(),
            coin: mine.to_owned(),
            amount: num(RESERVED),
        };
        let _running = register_running_swap_for_test(&ctx, Arc::new(legacy));
        assert_eq!(
            refused_coin(check_own_coins(&ctx, &uuid, role, false)),
            (mine.to_owned(), false),
            "{role:?}: a legacy swap's reservation"
        );
    }
}

/// Problem (a), the incoming side: another swap's reservation in the coin that pays the fee to spend the incoming
/// payment is subtracted too.
#[test]
fn another_swaps_reservation_in_the_receiving_coin_is_subtracted() {
    for role in [Role::Maker, Role::Taker] {
        let (mine, other) = role.coins();
        mock_balances(&[(mine, role.amount() + num(SEND_FEE)), (other, num(RECEIVE_FEE))], &[]);

        let ctx = node();
        let uuid = Uuid::new_v4();
        check_own_coins(&ctx, &uuid, role, true).unwrap_or_else(|e| panic!("{role:?}: the balance is enough: {e}"));

        reserve_v2_amount(
            &ctx,
            Uuid::new_v4(),
            LockedAmountV2Kind::SpendHeadroom,
            other,
            num(RESERVED),
        );
        assert_eq!(
            refused_coin(check_own_coins(&ctx, &uuid, role, true)),
            (other.to_owned(), true),
            "{role:?}"
        );
    }
}

/// R61: the check excludes the swap itself, so its own reservations, in either coin and of any kind, never block it.
#[test]
fn the_swaps_own_reservation_does_not_block_it() {
    for role in [Role::Maker, Role::Taker] {
        let (mine, other) = role.coins();
        mock_balances(&[(mine, role.amount() + num(SEND_FEE)), (other, num(RECEIVE_FEE))], &[]);

        let ctx = node();
        let uuid = Uuid::new_v4();
        reserve_v2_amount(&ctx, uuid, LockedAmountV2Kind::Volume, mine, role.amount());
        reserve_v2_amount(&ctx, uuid, LockedAmountV2Kind::SendFee, mine, num(SEND_FEE));
        reserve_v2_amount(&ctx, uuid, LockedAmountV2Kind::SpendHeadroom, other, num(RECEIVE_FEE));
        check_own_coins(&ctx, &uuid, role, true)
            .unwrap_or_else(|e| panic!("{role:?}: the swap's own reservation counted against it: {e}"));

        // The same reservations under another swap's identifier block it.
        let ctx = node();
        let another = Uuid::new_v4();
        reserve_v2_amount(&ctx, another, LockedAmountV2Kind::Volume, mine, role.amount());
        assert!(check_own_coins(&ctx, &uuid, role, true).is_err(), "{role:?}");
    }
}

/// Problem (b): the fee to spend the incoming payment is required in its coin when it is paid from the balance, and
/// not when the spend pays it out of the payment.
#[test]
fn the_fee_to_spend_the_incoming_payment_is_checked() {
    for role in [Role::Maker, Role::Taker] {
        let (mine, other) = role.coins();
        let ctx = node();
        let uuid = Uuid::new_v4();

        mock_balances(&[(mine, role.amount() + num(SEND_FEE)), (other, num("0.0019"))], &[]);
        assert_eq!(
            refused_coin(check_own_coins(&ctx, &uuid, role, true)),
            (other.to_owned(), true),
            "{role:?}: the receiving coin cannot pay the spend"
        );
        check_own_coins(&ctx, &uuid, role, false)
            .unwrap_or_else(|e| panic!("{role:?}: a spend paid out of the payment needs no balance: {e}"));

        mock_balances(&[(mine, role.amount() + num(SEND_FEE)), (other, num(RECEIVE_FEE))], &[]);
        check_own_coins(&ctx, &uuid, role, true).unwrap_or_else(|e| panic!("{role:?}: the balance is enough: {e}"));
    }
}

/// Problem (b), on the receiving side of a token: the fee to spend an incoming token payment is paid in the token's
/// platform coin and checked there.
#[test]
fn the_fee_to_spend_an_incoming_token_payment_is_checked_in_its_platform_coin() {
    for role in [Role::Maker, Role::Taker] {
        let (mine, _) = role.coins();
        let ctx = node();
        let uuid = Uuid::new_v4();
        let run = || {
            check(
                &ctx,
                &uuid,
                role,
                mine,
                fee(mine, SEND_FEE, false),
                "TKN",
                fee("ETH", RECEIVE_FEE, false),
            )
        };

        mock_balances(&[(mine, role.amount() + num(SEND_FEE))], &[("TKN", num("0.0019"))]);
        assert_eq!(refused_coin(run()), ("ETH".to_owned(), true), "{role:?}");

        mock_balances(&[(mine, role.amount() + num(SEND_FEE))], &[("TKN", num(RECEIVE_FEE))]);
        run().unwrap_or_else(|e| panic!("{role:?}: the platform coin pays the spend: {e}"));
    }
}

/// Problem (c): when the role pays a token, the fee to send it is required in the platform coin, not in the token.
/// The token's balance only has to cover the amount, and the platform coin's balance less the other swaps'
/// reservations in it has to cover the fee.
#[test]
fn a_token_payment_has_its_send_fee_checked_in_the_platform_coin() {
    for role in [Role::Maker, Role::Taker] {
        let (_, other) = role.coins();
        let ctx = node();
        let uuid = Uuid::new_v4();
        let run = || {
            check(
                &ctx,
                &uuid,
                role,
                "TKN",
                fee("ETH", SEND_FEE, false),
                other,
                fee(other, RECEIVE_FEE, true),
            )
        };

        // The token covers the amount alone, the platform coin covers the fee.
        mock_balances(&[("TKN", role.amount())], &[("TKN", num(SEND_FEE))]);
        run().unwrap_or_else(|e| panic!("{role:?}: the fee is not owed in the token: {e}"));

        // A token balance that would cover the amount and the fee does not stand in for the platform coin.
        mock_balances(&[("TKN", role.amount() + num(SEND_FEE))], &[("TKN", num("0.0009"))]);
        assert_eq!(refused_coin(run()), ("ETH".to_owned(), true), "{role:?}");

        // The token itself must cover the amount.
        mock_balances(&[("TKN", role.amount() - num(RESERVED))], &[("TKN", num(SEND_FEE))]);
        assert_eq!(refused_coin(run()), ("TKN".to_owned(), false), "{role:?}");

        // Another swap's reservation in the platform coin is subtracted from it.
        mock_balances(&[("TKN", role.amount())], &[("TKN", num(SEND_FEE))]);
        reserve_v2_amount(&ctx, Uuid::new_v4(), LockedAmountV2Kind::SendFee, "ETH", num(RESERVED));
        assert_eq!(refused_coin(run()), ("ETH".to_owned(), true), "{role:?}");
    }
}

/// R12: what the swap needs from one coin is summed. A maker paying ETH that receives a token on ETH needs the
/// volume, the fee to send its payment and the fee to spend the token payment, all in ETH.
#[test]
fn the_requirements_in_one_coin_are_summed() {
    let ctx = node();
    let uuid = Uuid::new_v4();
    let role = Role::Maker;
    let run = || {
        check(
            &ctx,
            &uuid,
            role,
            "ETH",
            fee("ETH", SEND_FEE, false),
            "TKN",
            fee("ETH", RECEIVE_FEE, false),
        )
    };
    let all = role.amount() + num(SEND_FEE) + num(RECEIVE_FEE);

    mock_balances(&[("ETH", all.clone())], &[("TKN", all.clone())]);
    run().unwrap_or_else(|e| panic!("the balance covers the sum: {e}"));

    // Enough for the volume and either fee alone, not for the sum.
    let short = all - num(RESERVED);
    mock_balances(&[("ETH", short.clone())], &[("TKN", short)]);
    assert_eq!(refused_coin(run()), ("ETH".to_owned(), false));
}

/// The balance of each of the two tokens' platform coin; both tokens read the same platform balance.
fn platform_of_two_tokens(eth: MmNumber) -> [(&'static str, MmNumber); 2] { [("TKA", eth.clone()), ("TKB", eth)] }

/// Two tokens on one platform: the fee to send the own token and the fee to spend the incoming one are summed in
/// the platform coin, and the own token covers the amount alone.
#[test]
fn the_fees_of_two_tokens_on_one_platform_are_summed() {
    for role in [Role::Maker, Role::Taker] {
        let ctx = node();
        let uuid = Uuid::new_v4();
        let run = || {
            check(
                &ctx,
                &uuid,
                role,
                "TKA",
                fee("ETH", SEND_FEE, false),
                "TKB",
                fee("ETH", RECEIVE_FEE, false),
            )
        };
        let fees = num(SEND_FEE) + num(RECEIVE_FEE);

        mock_balances(&[("TKA", role.amount())], &platform_of_two_tokens(fees.clone()));
        run().unwrap_or_else(|e| panic!("{role:?}: the platform coin covers both fees: {e}"));

        // Enough for either fee alone, not for both.
        mock_balances(
            &[("TKA", role.amount())],
            &platform_of_two_tokens(fees.clone() - num(RESERVED)),
        );
        assert_eq!(refused_coin(run()), ("ETH".to_owned(), true), "{role:?}");

        mock_balances(&[("TKA", role.amount() - num(RESERVED))], &platform_of_two_tokens(fees));
        assert_eq!(refused_coin(run()), ("TKA".to_owned(), false), "{role:?}");
    }
}

/// Another swap's lock in a platform coin that pays both fees is subtracted once from that coin's balance.
#[test]
fn another_swaps_lock_in_a_shared_platform_coin_is_subtracted_once() {
    for role in [Role::Maker, Role::Taker] {
        let ctx = node();
        let uuid = Uuid::new_v4();
        let run = || {
            check(
                &ctx,
                &uuid,
                role,
                "TKA",
                fee("ETH", SEND_FEE, false),
                "TKB",
                fee("ETH", RECEIVE_FEE, false),
            )
        };
        reserve_v2_amount(&ctx, Uuid::new_v4(), LockedAmountV2Kind::SendFee, "ETH", num(RESERVED));
        let with_lock = num(SEND_FEE) + num(RECEIVE_FEE) + num(RESERVED);

        mock_balances(&[("TKA", role.amount())], &platform_of_two_tokens(with_lock.clone()));
        run().unwrap_or_else(|e| panic!("{role:?}: the lock is subtracted once: {e}"));

        mock_balances(
            &[("TKA", role.amount())],
            &platform_of_two_tokens(with_lock - num("0.00001")),
        );
        assert_eq!(refused_coin(run()), ("ETH".to_owned(), true), "{role:?}");
    }
}
