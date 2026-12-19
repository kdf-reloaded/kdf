//! Every block header layout, one file each, and the one table a coin's selection is looked up in
//! (plan `docs/plans/utxo-header-layouts.md`, *Design*; CRD ch.37 §37.5).
//!
//! The table holds the layouts a coin can select today: the default ([`detect`]) and the layouts of
//! the `chain_variant` and `header_layout` values. The forms the default recognises by version
//! (`auxpow`, `equihash`, `firo`, `flux`, `kawpow`) and the plain 80-byte header (`bitcoin`) have their
//! own files and are read through the layouts that use them; no selection value names them yet.

pub(crate) mod auxpow;
pub(crate) mod bitcoin;
pub(crate) mod detect;
pub(crate) mod equihash;
pub(crate) mod firo;
pub(crate) mod flux;
pub(crate) mod kawpow;
mod kawpow_auxpow_mixed;
mod kerrigan;
mod lbry;
mod pivx;
pub(crate) mod qtum;
mod riecoin;

use super::layout::HeaderLayout;
use serialization::CoinVariant;

/// Every layout a coin can select, the default first. Each name appears once in the whole table.
pub static LAYOUTS: &[&dyn HeaderLayout] = &[
    &detect::Detect,
    &qtum::Qtum,
    &lbry::Lbry,
    &pivx::Pivx,
    &kerrigan::Kerrigan,
    &riecoin::Riecoin,
    &kawpow_auxpow_mixed::KawpowAuxpowMixed,
];

/// The layout of a coin that selects none: today's recognition by version (CRD ch.37 R37.5.4).
pub fn default_layout() -> &'static dyn HeaderLayout { &detect::Detect }

/// The layout `name` selects; exact and case-sensitive. `None` for a name no layout has.
pub fn by_name(name: &str) -> Option<&'static dyn HeaderLayout> {
    LAYOUTS.iter().copied().find(|layout| layout.names().contains(&name))
}

/// The layout of a coin variant value, for the callers that still select by [`CoinVariant`]. Leaves
/// together with that type.
pub fn for_variant(variant: CoinVariant) -> &'static dyn HeaderLayout {
    match variant {
        CoinVariant::Standard => &detect::Detect,
        CoinVariant::Qtum => &qtum::Qtum,
        CoinVariant::Riecoin => &riecoin::Riecoin,
        CoinVariant::KawpowAuxpowMixed => &kawpow_auxpow_mixed::KawpowAuxpowMixed,
        CoinVariant::Lbc => &lbry::Lbry,
        CoinVariant::Pivx => &pivx::Pivx,
        CoinVariant::Kerrigan => &kerrigan::Kerrigan,
    }
}
