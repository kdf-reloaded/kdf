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

/// The default layout (`detect`): a coin with no selection, and the `chain_variant` values `"BTC"`,
/// `"PPC"`, `"RICK"`, `"MORTY"` and `"RVN"`.
pub const DETECT: &dyn HeaderLayout = &detect::Detect;
/// The Qtum layout: `chain_variant` `"QTUM"`, and the QTUM and QRC20 protocol types without a key.
pub const QTUM: &dyn HeaderLayout = &qtum::Qtum;
/// The LBRY layout: `chain_variant` `"LBC"`.
pub const LBRY: &dyn HeaderLayout = &lbry::Lbry;
/// The PIVX layout: `chain_variant` `"PIVX"`.
pub const PIVX: &dyn HeaderLayout = &pivx::Pivx;
/// The Kerrigan layout: `chain_variant` `"KRGN"`.
pub const KERRIGAN: &dyn HeaderLayout = &kerrigan::Kerrigan;
/// The Riecoin layout: `header_layout` `"riecoin"`.
pub const RIECOIN: &dyn HeaderLayout = &riecoin::Riecoin;
/// The mixed KawPoW and merged-mined layout: `header_layout` `"kawpow_auxpow_mixed"`.
pub const KAWPOW_AUXPOW_MIXED: &dyn HeaderLayout = &kawpow_auxpow_mixed::KawpowAuxpowMixed;

/// Every layout a coin can select, the default first. Each name appears once in the whole table.
pub static LAYOUTS: &[&dyn HeaderLayout] = &[DETECT, QTUM, LBRY, PIVX, KERRIGAN, RIECOIN, KAWPOW_AUXPOW_MIXED];

/// The layout of a coin that selects none: today's recognition by version (CRD ch.37 R37.5.4).
pub fn default_layout() -> &'static dyn HeaderLayout { DETECT }

/// The layout `name` selects; exact and case-sensitive. `None` for a name no layout has.
pub fn by_name(name: &str) -> Option<&'static dyn HeaderLayout> {
    LAYOUTS.iter().copied().find(|layout| layout.names().contains(&name))
}
