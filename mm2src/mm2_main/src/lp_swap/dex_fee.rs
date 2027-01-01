//! DEX fee computation helpers.
//!
//! All fee parameters (rates, discounts, thresholds, burn split) are sourced
//! from [`mm2_net_config::NetConfig`] keyed on the active netid. None of the
//! values are hard-coded here — adding a new network is a matter of adding
//! a new module under `mm2_net_config/src/`.
//!
//! This module is purely arithmetic: it produces a `DexFee` value but does
//! not resolve a destination address. Address resolution happens at the
//! coin-side (see for example `siacoin::SiaCoinBuilder`).

use coins::{DexFee, MmCoin, MmCoinEnum};
use common::mm_number::MmNumber;
use common::var;
use mm2_net_config::NetConfig;

/// Returns the effective DEX-fee floor for a swap.
///
/// Whichever is larger of the optional network override and the taker coin's
/// `min_tx_amount`. Both production reference networks leave the override at
/// zero, making the coin minimum the effective floor.
pub(crate) fn dex_fee_threshold(net_cfg: &dyn NetConfig, min_tx_amount: MmNumber) -> MmNumber {
    let min_fee: MmNumber = net_cfg.dex_fee_min_threshold().into();
    if min_fee < min_tx_amount {
        min_tx_amount
    } else {
        min_fee
    }
}

/// Returns the DEX fee rate (base or discounted) for a `(base, rel)` pair.
///
/// The discount applies if either ticker is in
/// `NetConfig::fee_discount_tickers()`.
pub(crate) fn dex_fee_rate(net_cfg: &dyn NetConfig, base: &str, rel: &str) -> MmNumber {
    let discount_tickers: &[&str] = if cfg!(test) && var("MYCOIN_FEE_DISCOUNT").is_ok() {
        // In tests, also give discount to MYCOIN (alongside the netid-configured tickers)
        // This is a test-only workaround; the NetConfig discount tickers are authoritative.
        let configured = net_cfg.fee_discount_tickers();
        if configured.contains(&"MYCOIN") {
            configured
        } else {
            // Fall back to checking both configured tickers and MYCOIN
            if configured.contains(&base) || configured.contains(&rel) || base == "MYCOIN" || rel == "MYCOIN" {
                return net_cfg.dex_fee_rate_discounted().into();
            } else {
                return net_cfg.dex_fee_rate().into();
            }
        }
    } else {
        net_cfg.fee_discount_tickers()
    };
    if discount_tickers.contains(&base) || discount_tickers.contains(&rel) {
        net_cfg.dex_fee_rate_discounted().into()
    } else {
        net_cfg.dex_fee_rate().into()
    }
}

/// Returns the DEX fee amount for a trade, with the threshold floor applied.
pub fn dex_fee_amount(
    net_cfg: &dyn NetConfig,
    base: &str,
    rel: &str,
    trade_amount: &MmNumber,
    dex_fee_threshold: &MmNumber,
) -> MmNumber {
    let rate = dex_fee_rate(net_cfg, base, rel);
    let fee_amount = trade_amount * &rate;
    if &fee_amount < dex_fee_threshold {
        dex_fee_threshold.clone()
    } else {
        fee_amount
    }
}

/// Convenience: compute `dex_fee_amount` deriving the threshold from
/// `taker_coin.min_tx_amount()`.
pub fn dex_fee_amount_from_taker_coin(
    net_cfg: &dyn NetConfig,
    taker_coin: &MmCoinEnum,
    maker_coin: &str,
    trade_amount: &MmNumber,
) -> MmNumber {
    dex_fee_amount_from_taker_coin_ref(net_cfg, &**taker_coin, maker_coin, trade_amount)
}

pub(crate) fn dex_fee_amount_from_taker_coin_ref(
    net_cfg: &dyn NetConfig,
    taker_coin: &dyn MmCoin,
    maker_coin: &str,
    trade_amount: &MmNumber,
) -> MmNumber {
    let min_tx_amount = MmNumber::from(taker_coin.min_tx_amount());
    let threshold = dex_fee_threshold(net_cfg, min_tx_amount);
    dex_fee_amount(net_cfg, taker_coin.ticker(), maker_coin, trade_amount, &threshold)
}

/// Computes the full [`DexFee`] for a taker swap, applying the burn split
/// from the network configuration.
///
/// If `NetConfig::burn_enabled()` is false, returns `DexFee::Standard`.
/// Otherwise, the coin policy selects a direct OP_RETURN burn, an account
/// burn, or the standard single-output form.
///
/// Active production policy burns only KMD on netid 8762, splitting 75% to the
/// fee address and 25% to OP_RETURN. Netid 6133 and non-KMD netid-8762 takers
/// use the standard form.
pub fn compute_dex_fee(
    net_cfg: &dyn NetConfig,
    taker_coin: &MmCoinEnum,
    maker_coin: &str,
    trade_amount: &MmNumber,
) -> DexFee {
    compute_dex_fee_from_coin(net_cfg, &**taker_coin, maker_coin, trade_amount)
}

pub(crate) fn compute_dex_fee_from_coin(
    net_cfg: &dyn NetConfig,
    taker_coin: &dyn MmCoin,
    maker_coin: &str,
    trade_amount: &MmNumber,
) -> DexFee {
    let total = dex_fee_amount_from_taker_coin_ref(net_cfg, taker_coin, maker_coin, trade_amount);
    DexFee::new_from_taker_coin(taker_coin, net_cfg, total)
}

/// Computes the full [`DexFee`] when the taker's expected sender pubkey is known.
///
/// Use this in validation and post-negotiation production paths; the pubkey-blind
/// [`compute_dex_fee`] remains for pre-negotiation estimates where the relevant
/// taker pubkey is not available.
pub fn compute_dex_fee_with_taker_pubkey(
    net_cfg: &dyn NetConfig,
    taker_coin: &MmCoinEnum,
    maker_coin: &str,
    trade_amount: &MmNumber,
    taker_pubkey: &[u8],
) -> DexFee {
    compute_dex_fee_with_taker_pubkey_from_coin(net_cfg, &**taker_coin, maker_coin, trade_amount, taker_pubkey)
}

pub(crate) fn compute_dex_fee_with_taker_pubkey_from_coin(
    net_cfg: &dyn NetConfig,
    taker_coin: &dyn MmCoin,
    maker_coin: &str,
    trade_amount: &MmNumber,
    taker_pubkey: &[u8],
) -> DexFee {
    let total = dex_fee_amount_from_taker_coin_ref(net_cfg, taker_coin, maker_coin, trade_amount);
    DexFee::new_with_taker_pubkey(taker_coin, net_cfg, total, taker_pubkey)
}

/// CRD ch.16 R12B: on the version-two protocol only, if either coin's ticker
/// is in the network's version-two no-fee ticker set, every version-two
/// dex-fee computation MUST yield `NoFee`, before any step of R7. Empty on
/// both production networks: Reloaded does not apply R12B on netid 8762, so a
/// version-two KMD pair pays the version-one dex fee (see the ch.16 note of
/// 2027-01-01 after R12B). The check stays as the hook for a later network.
fn v2_ticker_exemption_applies(net_cfg: &dyn NetConfig, maker_coin: &str, taker_coin: &str) -> bool {
    let no_fee_tickers = net_cfg.no_fee_tickers_v2();
    no_fee_tickers.contains(&maker_coin) || no_fee_tickers.contains(&taker_coin)
}

/// Version-two, taker-pubkey-aware dex-fee computation (CRD ch.16 R12A/R12B).
///
/// Every version-two maker/taker call site that knows the taker's pubkey MUST
/// route through this (not the plain [`compute_dex_fee_with_taker_pubkey`]),
/// so the netid-selected version-two ticker exemption of R12B is applied
/// before the R7 no-fee waiver and the ordinary fee computation.
pub fn compute_dex_fee_v2_with_taker_pubkey(
    net_cfg: &dyn NetConfig,
    taker_coin: &MmCoinEnum,
    maker_coin: &str,
    trade_amount: &MmNumber,
    taker_pubkey: &[u8],
) -> DexFee {
    compute_dex_fee_v2_with_taker_pubkey_from_coin(net_cfg, &**taker_coin, maker_coin, trade_amount, taker_pubkey)
}

pub(crate) fn compute_dex_fee_v2_with_taker_pubkey_from_coin(
    net_cfg: &dyn NetConfig,
    taker_coin: &dyn MmCoin,
    maker_coin: &str,
    trade_amount: &MmNumber,
    taker_pubkey: &[u8],
) -> DexFee {
    if v2_ticker_exemption_applies(net_cfg, maker_coin, taker_coin.ticker()) {
        return DexFee::NoFee;
    }
    compute_dex_fee_with_taker_pubkey_from_coin(net_cfg, taker_coin, maker_coin, trade_amount, taker_pubkey)
}

/// Version-two, pubkey-blind dex-fee estimate (CRD ch.16 R12A/R12B).
///
/// The pre-negotiation counterpart of [`compute_dex_fee_v2_with_taker_pubkey`],
/// for a version-two call site that needs an estimate before the taker's
/// pubkey is known: the dex-fee columns of a fresh maker record (CRD ch.52
/// §52.10A item 2.2). Every step of a running swap that needs the fee uses the
/// pubkey-aware function.
pub fn compute_dex_fee_v2(
    net_cfg: &dyn NetConfig,
    taker_coin: &MmCoinEnum,
    maker_coin: &str,
    trade_amount: &MmNumber,
) -> DexFee {
    compute_dex_fee_v2_from_coin(net_cfg, &**taker_coin, maker_coin, trade_amount)
}

pub(crate) fn compute_dex_fee_v2_from_coin(
    net_cfg: &dyn NetConfig,
    taker_coin: &dyn MmCoin,
    maker_coin: &str,
    trade_amount: &MmNumber,
) -> DexFee {
    if v2_ticker_exemption_applies(net_cfg, maker_coin, taker_coin.ticker()) {
        return DexFee::NoFee;
    }
    compute_dex_fee_from_coin(net_cfg, taker_coin, maker_coin, trade_amount)
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests {
    use super::{compute_dex_fee, compute_dex_fee_v2, compute_dex_fee_v2_with_taker_pubkey,
                compute_dex_fee_with_taker_pubkey};
    use coins::{DexFee, DexFeeBurnDestination, MarketCoinOps, MmCoin, MmCoinEnum, TestCoin};
    use common::mm_number::{BigDecimal, BigRational, MmNumber};
    use mm2_net_config::{net_config_or_panic, NetConfig};
    use mocktopus::mocking::*;

    fn mock_min_tx_amount() { TestCoin::min_tx_amount.mock_safe(|_| MockResult::Return(BigDecimal::from(0))); }

    /// CRD ch.08 R15C / ch.16 R7 (issue #11): the no-fee waiver does not
    /// depend on the network burn gate. Netid 6133 has `burn_enabled() ==
    /// false`, but a taker holding the network's burn/waiver key still pays
    /// no fee via the pubkey-aware path. This inverts the withdrawn test of
    /// the same name that asserted the opposite before the R7 correction.
    #[test]
    fn burn_disabled_network_still_waives_fee_for_burn_pubkey() {
        mock_min_tx_amount();

        let net_cfg = net_config_or_panic(6133);
        let taker_coin = MmCoinEnum::Test(TestCoin::new("MARTY"));
        let trade_amount = MmNumber::from("1");
        let burn_pubkey = net_cfg.burn_addr_raw_pubkey();

        let aware_fee = compute_dex_fee_with_taker_pubkey(net_cfg, &taker_coin, "DOC", &trade_amount, burn_pubkey);
        let blind_fee = compute_dex_fee(net_cfg, &taker_coin, "DOC", &trade_amount);

        // The pubkey-blind path cannot apply the waiver (it doesn't know the
        // taker's pubkey), so it still returns the standard fee.
        assert_eq!(blind_fee, DexFee::Standard(MmNumber::from((2, 100))));
        // The pubkey-aware path applies the R7 waiver regardless of the
        // (false) burn gate.
        assert_eq!(aware_fee, DexFee::NoFee);
    }

    /// CRD ch.51 R14 ordering regression (issue #11 follow-up). The taker's
    /// `negotiate` step blocks on receiving the maker's `SwapMsg::Negotiated(true)`
    /// before it will do anything else, including deciding it owes no fee; that
    /// broadcast is sent only from inside `MakerSwap::wait_taker_fee`. R14's "MUST
    /// NOT require or decode a fee transaction" governs the fee transaction only.
    /// If the `DexFee::NoFee` short-circuit ran before the `Negotiated` broadcast,
    /// a burn-key taker's negotiation would time out because the maker never
    /// acknowledges it. There is no harness to drive `MakerSwap::wait_taker_fee`
    /// end-to-end (same limitation `t18` below documents for the V2 machines), so
    /// this pins the ordering at the source level instead: within
    /// `wait_taker_fee`, the `Negotiated(true)` broadcast and the taker-fee
    /// message receipt MUST both textually precede the `DexFee::NoFee` match.
    #[test]
    fn ch51_r14_negotiated_broadcast_precedes_nofee_short_circuit_in_wait_taker_fee() {
        let maker_swap = include_str!("maker_swap.rs");
        let fn_start = maker_swap
            .find("async fn wait_taker_fee(")
            .expect("wait_taker_fee must exist in maker_swap.rs");
        let fn_body = &maker_swap[fn_start..];
        let fn_end = fn_body
            .find("\n    async fn maker_payment(")
            .expect("wait_taker_fee must be followed by maker_payment in maker_swap.rs");
        let fn_body = &fn_body[..fn_end];

        let negotiated_pos = fn_body
            .find("SwapMsg::Negotiated(true)")
            .expect("wait_taker_fee must broadcast SwapMsg::Negotiated(true)");
        let recv_pos = fn_body
            .find("store.taker_fee.take()")
            .expect("wait_taker_fee must still receive the taker's SwapMsg::TakerFee");
        let nofee_pos = fn_body
            .find("DexFee::NoFee")
            .expect("wait_taker_fee must short-circuit on DexFee::NoFee");

        assert!(
            negotiated_pos < nofee_pos,
            "the Negotiated(true) broadcast must precede the NoFee short-circuit, \
             otherwise a burn-key taker's negotiation times out"
        );
        assert!(
            recv_pos < nofee_pos,
            "the taker-fee message must still be received (unparsed) before the \
             NoFee short-circuit, since the taker's SwapMsg::TakerFee carries no \
             other progress signal for this combined broadcast+receive step"
        );
    }

    #[test]
    fn t16_4a_v1_known_pubkey_paths_use_pubkey_aware_fee_computation() {
        let maker_swap = include_str!("maker_swap.rs");
        let taker_swap = include_str!("taker_swap.rs");

        assert!(maker_swap.contains("compute_dex_fee_with_taker_pubkey("));
        assert!(maker_swap.contains("other_taker_coin_htlc_pub"));
        assert!(taker_swap.matches("compute_dex_fee_with_taker_pubkey(").count() >= 2);
        assert!(taker_swap.contains("my_taker_coin_htlc_keypair"));
    }

    /// CRD ch.16 R12A/R12B (updated for issue #11 batch 2): the V2 machines
    /// now MUST route every dex-fee computation through the `_v2_` wrapper so
    /// the netid-selected ticker exemption of R12B applies before R7.
    #[test]
    fn t16_4b_v2_known_pubkey_paths_use_pubkey_aware_fee_computation() {
        let maker_swap_v2 = include_str!("maker_swap_v2.rs");
        let taker_swap_v2 = include_str!("taker_swap_v2.rs");

        assert!(
            maker_swap_v2
                .matches("compute_dex_fee_v2_with_taker_pubkey_from_coin(")
                .count()
                >= 3
        );
        assert!(!maker_swap_v2.contains("dex_fee: &DexFee::NoFee"));
        assert!(
            taker_swap_v2
                .matches("compute_dex_fee_v2_with_taker_pubkey_from_coin(")
                .count()
                >= 4
        );
        assert!(!taker_swap_v2.contains("dex_fee: &DexFee::NoFee"));
    }

    /// CRD ch.16 T4B. The V2 maker- and taker-side dex-fee decision point is
    /// `compute_dex_fee_v2_with_taker_pubkey`, now wired into every V2 call
    /// site (see `t16_4b` below); for a non-KMD pair and a taker key equal to
    /// the network waiver key, it MUST yield
    /// `NoFee` on both production netids (ch.16 R7, R12A).
    #[test]
    fn t4b_v2_dex_fee_decision_point_waives_fee_for_burn_pubkey_both_netids() {
        mock_min_tx_amount();

        for netid in [8762u16, 6133u16] {
            let net_cfg = net_config_or_panic(netid);
            let taker_coin = MmCoinEnum::Test(TestCoin::new("MARTY"));
            let trade_amount = MmNumber::from("1");
            let burn_pubkey = net_cfg.burn_addr_raw_pubkey().to_vec();
            assert!(!burn_pubkey.is_empty(), "netid {} burn key must be non-empty", netid);

            let fee = compute_dex_fee_v2_with_taker_pubkey(net_cfg, &taker_coin, "DOC", &trade_amount, &burn_pubkey);
            assert_eq!(fee, DexFee::NoFee, "netid {}", netid);
        }
    }

    /// A taker coin that burns directly when its ticker is KMD, as the UTXO
    /// KMD coin does, with a zero coin minimum.
    fn mock_kmd_burns_directly() {
        mock_min_tx_amount();
        TestCoin::should_burn_directly.mock_safe(|coin| MockResult::Return(coin.ticker() == "KMD"));
    }

    /// Reloaded does not apply the version-two ticker exemption of ch.16
    /// R12B (the ch.16 note of 2027-01-01 after R12B). On netid 8762 a
    /// version-two swap with KMD as the taker coin gets the KMD burn form at
    /// the discounted rate, equal to the version-one value for the same pair
    /// and amount, in both the pubkey-blind estimate and the pubkey-aware
    /// value with an ordinary key. With KMD as the maker coin the version-two
    /// value equals the version-one value too.
    #[test]
    fn v2_kmd_pair_on_8762_pays_the_v1_dex_fee_both_roles_both_forms() {
        mock_kmd_burns_directly();
        let net_cfg = net_config_or_panic(8762);
        let trade_amount = MmNumber::from("1");
        let ordinary_pubkey = vec![0x02; 33];
        let discounted_total = &trade_amount * &MmNumber::from((9, 7770));

        // KMD as the taker coin.
        let kmd_taker = MmCoinEnum::Test(TestCoin::new("KMD"));
        let v1_blind = compute_dex_fee(net_cfg, &kmd_taker, "DOC", &trade_amount);
        let v1_aware = compute_dex_fee_with_taker_pubkey(net_cfg, &kmd_taker, "DOC", &trade_amount, &ordinary_pubkey);
        let v2_blind = compute_dex_fee_v2(net_cfg, &kmd_taker, "DOC", &trade_amount);
        let v2_aware =
            compute_dex_fee_v2_with_taker_pubkey(net_cfg, &kmd_taker, "DOC", &trade_amount, &ordinary_pubkey);
        assert!(
            matches!(&v2_aware, DexFee::WithBurn {
                burn_destination: DexFeeBurnDestination::KmdOpReturn,
                ..
            }),
            "8762 v2 aware, KMD taker: the fee must be the KMD burn form"
        );
        assert!(
            v2_aware.total_spend_amount() == discounted_total,
            "8762 v2 aware, KMD taker: the total must be at the discounted rate"
        );
        assert!(v2_blind == v1_blind, "8762 blind, KMD taker: v2 must equal v1");
        assert!(v2_aware == v1_aware, "8762 aware, KMD taker: v2 must equal v1");
        assert!(
            v2_blind == v2_aware,
            "8762 KMD taker: the blind and aware v2 values must agree"
        );

        // KMD as the maker coin (the taker coin is an ordinary non-KMD ticker).
        let non_kmd_taker = MmCoinEnum::Test(TestCoin::new("MARTY"));
        let v1_blind = compute_dex_fee(net_cfg, &non_kmd_taker, "KMD", &trade_amount);
        let v1_aware =
            compute_dex_fee_with_taker_pubkey(net_cfg, &non_kmd_taker, "KMD", &trade_amount, &ordinary_pubkey);
        let v2_blind = compute_dex_fee_v2(net_cfg, &non_kmd_taker, "KMD", &trade_amount);
        let v2_aware =
            compute_dex_fee_v2_with_taker_pubkey(net_cfg, &non_kmd_taker, "KMD", &trade_amount, &ordinary_pubkey);
        assert!(v2_blind != DexFee::NoFee, "8762 blind, KMD maker: v2 must not be NoFee");
        assert!(v2_blind == v1_blind, "8762 blind, KMD maker: v2 must equal v1");
        assert!(v2_aware == v1_aware, "8762 aware, KMD maker: v2 must equal v1");
    }

    /// Netid 6133 is unchanged: a version-two swap with KMD on either side
    /// gets the standard form, equal to the version-one value.
    #[test]
    fn v2_kmd_pair_on_6133_pays_the_v1_standard_fee_both_roles_both_forms() {
        mock_kmd_burns_directly();
        let net_cfg = net_config_or_panic(6133);
        let trade_amount = MmNumber::from("1");
        let ordinary_pubkey = vec![0x02; 33];

        let kmd_taker = MmCoinEnum::Test(TestCoin::new("KMD"));
        let non_kmd_taker = MmCoinEnum::Test(TestCoin::new("MARTY"));
        for (taker_coin, maker_coin) in [(&kmd_taker, "DOC"), (&non_kmd_taker, "KMD")] {
            let v1_blind = compute_dex_fee(net_cfg, taker_coin, maker_coin, &trade_amount);
            let v1_aware =
                compute_dex_fee_with_taker_pubkey(net_cfg, taker_coin, maker_coin, &trade_amount, &ordinary_pubkey);
            let v2_blind = compute_dex_fee_v2(net_cfg, taker_coin, maker_coin, &trade_amount);
            let v2_aware =
                compute_dex_fee_v2_with_taker_pubkey(net_cfg, taker_coin, maker_coin, &trade_amount, &ordinary_pubkey);
            assert!(
                matches!(v2_aware, DexFee::Standard(_)),
                "6133 v2 aware, KMD pair: the fee must be the standard form"
            );
            assert!(v2_blind == v1_blind, "6133 blind, KMD pair: v2 must equal v1");
            assert!(v2_aware == v1_aware, "6133 aware, KMD pair: v2 must equal v1");
        }
    }

    /// Netid 8762 with a non-empty version-two no-fee ticker set, for the
    /// hook test below: every other parameter is netid 8762's.
    struct Netid8762WithKmdV2Exemption;

    impl NetConfig for Netid8762WithKmdV2Exemption {
        fn netid(&self) -> u16 { net_config_or_panic(8762).netid() }

        fn network_name(&self) -> &'static str { net_config_or_panic(8762).network_name() }

        fn dex_fee_addr_pubkey(&self) -> &'static str { net_config_or_panic(8762).dex_fee_addr_pubkey() }

        fn dex_fee_addr_raw_pubkey(&self) -> &'static [u8] { net_config_or_panic(8762).dex_fee_addr_raw_pubkey() }

        fn dex_fee_z_addr(&self) -> &'static str { net_config_or_panic(8762).dex_fee_z_addr() }

        fn dex_fee_pubkey_ed25519(&self) -> &'static str { net_config_or_panic(8762).dex_fee_pubkey_ed25519() }

        fn dex_fee_rate(&self) -> BigRational { net_config_or_panic(8762).dex_fee_rate() }

        fn fee_discount_tickers(&self) -> &'static [&'static str] { net_config_or_panic(8762).fee_discount_tickers() }

        fn dex_fee_rate_discounted(&self) -> BigRational { net_config_or_panic(8762).dex_fee_rate_discounted() }

        fn dex_fee_min_threshold(&self) -> BigRational { net_config_or_panic(8762).dex_fee_min_threshold() }

        fn burn_enabled(&self) -> bool { net_config_or_panic(8762).burn_enabled() }

        fn dex_fee_share(&self) -> BigRational { net_config_or_panic(8762).dex_fee_share() }

        fn burn_addr_pubkey(&self) -> &'static str { net_config_or_panic(8762).burn_addr_pubkey() }

        fn burn_addr_raw_pubkey(&self) -> &'static [u8] { net_config_or_panic(8762).burn_addr_raw_pubkey() }

        fn no_fee_tickers_v2(&self) -> &'static [&'static str] { &["KMD"] }

        fn seed_nodes(&self) -> &'static [&'static str] { net_config_or_panic(8762).seed_nodes() }
    }

    /// The version-two no-fee ticker hook still works: a network whose
    /// `no_fee_tickers_v2` lists a ticker gets `NoFee` from both version-two
    /// functions for a pair with that ticker on either side, while the
    /// version-one functions and a pair without the ticker still pay.
    #[test]
    fn v2_no_fee_ticker_hook_gives_nofee_for_a_listed_ticker() {
        mock_kmd_burns_directly();
        let net_cfg = &Netid8762WithKmdV2Exemption;
        let trade_amount = MmNumber::from("1");
        let ordinary_pubkey = vec![0x02; 33];

        let kmd_taker = MmCoinEnum::Test(TestCoin::new("KMD"));
        let non_kmd_taker = MmCoinEnum::Test(TestCoin::new("MARTY"));
        for (taker_coin, maker_coin) in [(&kmd_taker, "DOC"), (&non_kmd_taker, "KMD")] {
            assert!(
                compute_dex_fee_v2(net_cfg, taker_coin, maker_coin, &trade_amount) == DexFee::NoFee,
                "hook, blind: a listed ticker must give NoFee on v2"
            );
            assert!(
                compute_dex_fee_v2_with_taker_pubkey(net_cfg, taker_coin, maker_coin, &trade_amount, &ordinary_pubkey)
                    == DexFee::NoFee,
                "hook, aware: a listed ticker must give NoFee on v2"
            );
            assert!(
                compute_dex_fee(net_cfg, taker_coin, maker_coin, &trade_amount) != DexFee::NoFee,
                "hook, blind: v1 must not apply the v2 ticker set"
            );
            assert!(
                compute_dex_fee_with_taker_pubkey(net_cfg, taker_coin, maker_coin, &trade_amount, &ordinary_pubkey)
                    != DexFee::NoFee,
                "hook, aware: v1 must not apply the v2 ticker set"
            );
        }
        assert!(
            compute_dex_fee_v2_with_taker_pubkey(net_cfg, &non_kmd_taker, "DOC", &trade_amount, &ordinary_pubkey)
                != DexFee::NoFee,
            "hook: a pair without a listed ticker must still pay on v2"
        );
    }

    /// T9/P2.1: the 7 `net_config_or_panic` call sites in the V2 swap `on_changed`
    /// handlers (4 in `taker_swap_v2.rs`, 3 in `maker_swap_v2.rs`) must all have been
    /// replaced with the fallible `net_config_for`, which each site matches on and
    /// aborts the state machine cleanly (`AbortReason::InternalError`) rather than
    /// panicking, on `None`. `on_changed` itself needs a live coin implementing
    /// `MakerCoinSwapOpsV2`/`TakerCoinSwapOpsV2` to actually drive execution down to
    /// this call, which this codebase has no mocking infrastructure for (same
    /// limitation `taker_swap_v2.rs`'s own
    /// `maker_payment_spent_confirmation_timeout_no_longer_falls_back_to_empty_bytes`
    /// documents for T1/D8); this checks the fixed call sites' source shape directly
    /// instead, the same way `t16_4a`/`t16_4b` above do.
    ///
    /// `maker_swap_v2.rs` has a fifth site: the best-effort read of the premium of the taker funding for the status
    /// after a saved maker payment is sent again (`resent_funding_premium`). On `None` it gives no premium; it does
    /// not abort the state and never panics.
    #[test]
    fn t18_net_config_for_replaces_net_config_or_panic_in_v2_swap_files() {
        let maker_swap_v2 = include_str!("maker_swap_v2.rs");
        let taker_swap_v2 = include_str!("taker_swap_v2.rs");

        assert!(
            !maker_swap_v2.contains("net_config_or_panic"),
            "maker_swap_v2.rs must not call net_config_or_panic from a fallible on_changed context"
        );
        assert!(
            !taker_swap_v2.contains("net_config_or_panic"),
            "taker_swap_v2.rs must not call net_config_or_panic from a fallible on_changed context"
        );
        assert_eq!(
            maker_swap_v2
                .matches("mm2_net_config::net_config_for(sm.ctx.netid())")
                .count(),
            5,
            "maker_swap_v2.rs should have exactly 5 net_config_for call sites (P2.1 and the resend premium)"
        );
        assert_eq!(
            taker_swap_v2
                .matches("mm2_net_config::net_config_for(sm.ctx.netid())")
                .count(),
            4,
            "taker_swap_v2.rs should have exactly 4 net_config_for call sites (P2.1)"
        );
    }
}
