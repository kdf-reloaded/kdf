//! Every block header layout, one file each, and the one table a coin's selection is looked up in
//! (plan `docs/plans/utxo-header-layouts.md`, *Design*; CRD ch.37 §37.5, §37.5.14).
//!
//! The table holds every layout a coin can select by either key, `chain_variant` or `header_layout`,
//! with the names it is selected by. The default ([`detect`]) reads a coin without a key. The forms
//! several layouts share (`auxpow`, `bitcoin`, `equihash`, `firo`, `flux`, `kawpow`) are read in one
//! place, the file of the layout that has the form's name.

pub(crate) mod auxpow;
pub(crate) mod bitcoin;
mod bitcoin_atom;
pub(crate) mod detect;
pub(crate) mod equihash;
pub(crate) mod firo;
pub(crate) mod flux;
pub(crate) mod kawpow;
mod kawpow_auxpow_mixed;
mod kawpow_by_version;
mod kerrigan;
mod lbry;
mod pivx;
mod primecoin;
pub(crate) mod qtum;
mod riecoin;

use super::layout::HeaderLayout;

pub use detect::{form_read_by_default, HeaderForm};

/// The default layout (`detect`): a coin with no selection, and a coin that selects it by name. Each
/// header is read in the form its version value names (CRD ch.37 R37.5.4).
pub const DETECT: &dyn HeaderLayout = &detect::Detect;
/// The standard layout: std-80 only (`BTC`, `PPC`; CRD ch.37 R37.5.3).
pub const BITCOIN: &dyn HeaderLayout = &bitcoin::Bitcoin;
/// The Equihash layout: the Equihash form for every version value (`equihash`, `RICK`, `MORTY`).
pub const EQUIHASH: &dyn HeaderLayout = &equihash::Equihash;
/// The merged-mining layout: the merged-mining form with the flag, std-80 without it (`auxpow`).
pub const AUXPOW: &dyn HeaderLayout = &auxpow::Auxpow;
/// The Firo layout: the Firo forms for the version `0x20001000`, std-80 otherwise (`firo`).
pub const FIRO: &dyn HeaderLayout = &firo::Firo;
/// The Flux layout: the proof-of-node form for version 100, the Equihash form otherwise (`flux`).
pub const FLUX: &dyn HeaderLayout = &flux::Flux;
/// The KawPoW layout by version: the KawPoW form for the version `0x30000000`, std-80 otherwise (`RVN`).
pub const KAWPOW_BY_VERSION: &dyn HeaderLayout = &kawpow_by_version::KawpowByVersion;
/// The KawPoW layout: the KawPoW form for every version value (`kawpow`).
pub const KAWPOW: &dyn HeaderLayout = &kawpow::Kawpow;
/// The Qtum layout: `chain_variant` `"QTUM"`, and the QTUM and QRC20 protocol types without a key.
pub const QTUM: &dyn HeaderLayout = &qtum::Qtum;
/// The LBRY layout: `chain_variant` `"LBC"`.
pub const LBRY: &dyn HeaderLayout = &lbry::Lbry;
/// The PIVX layout: `chain_variant` `"PIVX"`.
pub const PIVX: &dyn HeaderLayout = &pivx::Pivx;
/// The Kerrigan layout: `chain_variant` `"KRGN"`.
pub const KERRIGAN: &dyn HeaderLayout = &kerrigan::Kerrigan;
/// The Riecoin layout: `riecoin`.
pub const RIECOIN: &dyn HeaderLayout = &riecoin::Riecoin;
/// The mixed KawPoW and merged-mined layout: `kawpow_auxpow_mixed`.
pub const KAWPOW_AUXPOW_MIXED: &dyn HeaderLayout = &kawpow_auxpow_mixed::KawpowAuxpowMixed;
/// The Bitcoin Atom layout: std-80, from the chain's fork height followed by a flags word
/// (`bitcoin_atom`).
pub const BITCOIN_ATOM: &dyn HeaderLayout = &bitcoin_atom::BitcoinAtom;
/// The Primecoin layout: std-80 followed by the length-prefixed prime-chain multiplier (`primecoin`).
pub const PRIMECOIN: &dyn HeaderLayout = &primecoin::Primecoin;

/// Every layout a coin can select, the default first, in the order of the table of CRD ch.37
/// R37.5.14. Each name appears once in the whole table.
pub static LAYOUTS: &[&dyn HeaderLayout] = &[
    DETECT,
    BITCOIN,
    EQUIHASH,
    AUXPOW,
    FIRO,
    FLUX,
    KAWPOW_BY_VERSION,
    KAWPOW,
    QTUM,
    LBRY,
    PIVX,
    KERRIGAN,
    RIECOIN,
    KAWPOW_AUXPOW_MIXED,
    BITCOIN_ATOM,
    PRIMECOIN,
];

/// The layout of a coin that selects none: today's recognition by version (CRD ch.37 R37.5.4).
pub fn default_layout() -> &'static dyn HeaderLayout { DETECT }

/// The layout `name` selects; exact and case-sensitive. `None` for a name no layout has.
pub fn by_name(name: &str) -> Option<&'static dyn HeaderLayout> {
    LAYOUTS.iter().copied().find(|layout| layout.names().contains(&name))
}

/// Every name of the table, in table order, each layout's preferred name first.
pub fn names() -> impl Iterator<Item = &'static str> {
    LAYOUTS.iter().flat_map(|layout| layout.names().iter().copied())
}
