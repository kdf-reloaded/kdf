//! The amounts that are shown cut at a coin's decimals (see `mm2_number::display_truncated`) must be exactly the
//! amounts that the conversion to the coin's smallest units moves, in every coin family that has such a conversion:
//! cutting for display never shows a figure that differs from what the chain receives.

use crate::eth::{u256_to_big_decimal, wei_from_big_decimal};
use crate::utxo::sat_from_big_decimal;
use mm2_number::BigDecimal;
use mm2_number::{display_rounded_up, display_truncated, BigRational, MmNumber};

/// A small deterministic generator, so that the test needs no new dependency and is repeatable.
struct Lcg(u64);

impl Lcg {
    fn next(&mut self) -> u64 {
        self.0 = self
            .0
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        self.0 >> 11
    }
}

/// The 100-digit long form of `n / d`, as every division in the swap code produces it.
fn long_form(n: u64, d: u64) -> BigDecimal { MmNumber::from(BigRational::new(n.into(), d.into())).to_decimal() }

#[test]
fn truncated_display_gives_the_unit_count_of_the_utxo_conversion() {
    let mut rng = Lcg(0x5eed);
    for decimals in [0u8, 1, 6, 8, 9] {
        for _ in 0..400 {
            let d = rng.next() % 9_999 + 1;
            // keep the value below 10^9 so that the unit count fits u64 at every tested decimals
            let n = rng.next() % (d * 1_000_000);
            let value = long_form(n, d);
            let shown = display_truncated(&value, decimals);
            assert!(shown <= value);
            assert_eq!(
                sat_from_big_decimal(&shown, decimals).unwrap(),
                sat_from_big_decimal(&value, decimals).unwrap(),
                "{value} at {decimals}"
            );
            // The shown figure has no more places than the decimals.
            assert!(shown.as_bigint_and_exponent().1 <= i64::from(decimals).max(0));
        }
    }
}

#[test]
fn truncated_display_gives_the_unit_count_of_the_evm_conversion() {
    let mut rng = Lcg(0xe7e);
    for decimals in [0u8, 6, 8, 18] {
        for _ in 0..400 {
            let d = rng.next() % 99_999 + 1;
            let n = rng.next() % (d * 100_000_000);
            let value = long_form(n, d);
            let shown = display_truncated(&value, decimals);
            let units = wei_from_big_decimal(&value, decimals).unwrap();
            assert_eq!(
                wei_from_big_decimal(&shown, decimals).unwrap(),
                units,
                "{value} at {decimals}"
            );
            // and reading the units back gives the shown figure
            assert_eq!(
                u256_to_big_decimal(units, decimals).unwrap(),
                shown,
                "{value} at {decimals}"
            );
        }
    }
}

#[test]
fn rounded_up_figure_is_enough_to_cover_the_exact_requirement() {
    for decimals in [0u8, 6, 8, 18] {
        let one_third = long_form(1, 3);
        let required = display_rounded_up(&one_third, decimals);
        assert!(required >= one_third);
        // one unit more than the truncated figure, in units of the coin
        let truncated_units = sat_from_big_decimal(&display_truncated(&one_third, decimals), decimals.min(9)).ok();
        let required_units = sat_from_big_decimal(&required, decimals.min(9)).ok();
        if decimals <= 9 {
            assert_eq!(required_units.unwrap(), truncated_units.unwrap() + 1);
        }
    }
    // A value that is exact at the decimals is not moved.
    let exact: BigDecimal = "0.5".parse().unwrap();
    assert_eq!(display_rounded_up(&exact, 8), exact);
}
