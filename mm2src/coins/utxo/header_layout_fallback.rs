//! How a coin's header keys select its header layout (CRD ch.37 R37.5.1, R37.5.9, R37.5.14), and the
//! structural fallback for header reads of a coin that has no `protocol.header_layout` key (CRD ch.37
//! R37.5.9e). The cascade lives here, in the coins layer; `kdf_chain` only offers the per-layout readers
//! and the one table of layouts and names.

use super::header_time_only::TimeOnlyStep;
use super::UtxoCoinConf;
use chain::header_layouts::{self, HeaderForm};
use chain::{BlockHeader, HeaderLayout};
use std::cell::Cell;
use std::collections::BTreeSet;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

/// The layouts tried, in order, after the standard read of a list or lone header fails exact
/// consumption. The first one that parses with exact consumption wins.
pub(crate) const FALLBACK_CASCADE: [&dyn HeaderLayout; 2] =
    [header_layouts::RIECOIN, header_layouts::KAWPOW_AUXPOW_MIXED];

/// Every name either header key accepts, in the order of the layout table, as a coin entry writes it
/// (each quoted), for error texts.
pub(crate) fn accepted_layout_names() -> String {
    header_layouts::names()
        .map(|name| format!("\"{name}\""))
        .collect::<Vec<_>>()
        .join(", ")
}

/// A value of a coin's header key, `protocol.chain_variant` or `protocol.header_layout`: the name as the
/// entry writes it, one of the names of the layout table (CRD ch.37 R37.5.14), and the layout it selects.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct HeaderKeyValue {
    /// The value as written; for `chain_variant` also the coin's family for the node switch
    /// `header_layout_fallback_families` (R37.5.14c).
    pub name: &'static str,
    /// The table entry the name selects.
    pub layout: &'static dyn HeaderLayout,
}

impl HeaderKeyValue {
    /// The value `value` names, or `None` for a value that is not a name of the layout table. Exact and
    /// case-sensitive.
    pub(crate) fn from_value(value: &str) -> Option<Self> {
        let layout = header_layouts::by_name(value)?;
        let name = layout.names().iter().copied().find(|name| *name == value)?;
        Some(HeaderKeyValue { name, layout })
    }
}

/// The nine `chain_variant` spellings of CRD ch.37 R37.5.1 (R37.5.11): the families the node switch
/// `header_layout_fallback_families` may name. The nine spellings live in [`ChainVariant::name`] and
/// nowhere else; which layout each selects is the layout table's (R37.5.14).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChainVariant {
    Btc,
    Qtum,
    Lbc,
    Ppc,
    Rick,
    Morty,
    Rvn,
    Pivx,
    /// Kerrigan, whose header layout follows the mining algorithm of each header (CRD ch.37 R37.5.11).
    /// Opt-in: the structural fallback of R37.5.9e never reads this layout.
    Krgn,
}

impl ChainVariant {
    pub const ALL: [ChainVariant; 9] = [
        ChainVariant::Btc,
        ChainVariant::Qtum,
        ChainVariant::Lbc,
        ChainVariant::Ppc,
        ChainVariant::Rick,
        ChainVariant::Morty,
        ChainVariant::Rvn,
        ChainVariant::Pivx,
        ChainVariant::Krgn,
    ];

    /// The `chain_variant` spelling of this family, as coin files carry it.
    pub const fn name(self) -> &'static str {
        match self {
            ChainVariant::Btc => "BTC",
            ChainVariant::Qtum => "QTUM",
            ChainVariant::Lbc => "LBC",
            ChainVariant::Ppc => "PPC",
            ChainVariant::Rick => "RICK",
            ChainVariant::Morty => "MORTY",
            ChainVariant::Rvn => "RVN",
            ChainVariant::Pivx => "PIVX",
            ChainVariant::Krgn => "KRGN",
        }
    }

    /// The family a spelling names; exact and case-sensitive.
    pub fn from_name(value: &str) -> Option<Self> { Self::ALL.into_iter().find(|v| v.name() == value) }

    /// The spellings, comma-separated, for error texts.
    pub fn names() -> String { Self::ALL.map(ChainVariant::name).join(", ") }
}

/// The family a coin belongs to for the purposes of the `header_layout_fallback_families` switch:
/// its `chain_variant` value as written, or `"BTC"` when the key is absent (CRD ch.37 R37.5.9e, "Family
/// before and after D1"; R37.5.14c). A value outside the nine spellings of [`ChainVariant`] is never in
/// the switch. The protocol-type Qtum reader of a keyless QTUM/QRC20 coin is a reader choice, not a
/// family name.
pub(crate) fn coin_family(conf: &UtxoCoinConf) -> &'static str { family_of(conf.chain_variant) }

/// The family of a coin whose `chain_variant` key is `chain_variant` (see [`coin_family`]).
fn family_of(chain_variant: Option<HeaderKeyValue>) -> &'static str {
    chain_variant.map_or(ChainVariant::Btc.name(), |value| value.name)
}

/// The keys of one coin entry that select how the headers of its chain are read, with the node switch
/// `header_layout_fallback_families` (CRD ch.37 R37.5.1a, R37.5.9a, R37.5.9e).
pub(crate) struct HeaderKeys<'a> {
    /// The entry's ticker, named by the fallback's log line.
    pub(crate) ticker: &'a str,
    /// The layout the `protocol.header_layout` key pins.
    pub(crate) header_layout: Option<&'static dyn HeaderLayout>,
    /// The `protocol.chain_variant` key.
    pub(crate) chain_variant: Option<HeaderKeyValue>,
    /// The reader of an entry with neither key, by its protocol type.
    pub(crate) protocol_header_reader: &'static dyn HeaderLayout,
    /// The node switch `header_layout_fallback_families`.
    pub(crate) fallback_families: &'a [String],
}

impl<'a> HeaderKeys<'a> {
    /// The keys of a built coin configuration.
    fn of_conf(conf: &'a UtxoCoinConf) -> Self {
        HeaderKeys {
            ticker: &conf.ticker,
            header_layout: conf.header_layout,
            chain_variant: conf.chain_variant,
            protocol_header_reader: conf.protocol_header_reader,
            fallback_families: &conf.header_layout_fallback_families,
        }
    }
}

/// The right to fall back for one coin, plus the once-per-activation log flag. Exists only for a coin
/// that has no `header_layout` key and whose family is in the node switch's set.
#[derive(Clone, Debug)]
pub struct HeaderLayoutFallback {
    ticker: String,
    logged: Arc<AtomicBool>,
}

impl HeaderLayoutFallback {
    /// `None` when the coin pins its layout with `header_layout` (the fallback is then never
    /// consulted) or when its family is not in `header_layout_fallback_families`.
    pub(crate) fn for_conf(conf: &UtxoCoinConf) -> Option<Self> {
        Self::for_keys(&HeaderKeys::of_conf(conf), conf.header_layout_fallback_logged.clone())
    }

    /// [`Self::for_conf`] for the keys `keys`, logging through the flag `logged`.
    fn for_keys(keys: &HeaderKeys<'_>, logged: Arc<AtomicBool>) -> Option<Self> {
        if keys.header_layout.is_some() {
            return None;
        }
        let family = family_of(keys.chain_variant);
        if !keys.fallback_families.iter().any(|f| f == family) {
            return None;
        }
        Some(HeaderLayoutFallback {
            ticker: keys.ticker.to_owned(),
            logged,
        })
    }

    /// Records that the fallback chose `layout`, one of [`FALLBACK_CASCADE`]; logs once per coin per
    /// activation.
    fn chosen(&self, layout: &dyn HeaderLayout) {
        if self.logged.swap(true, Ordering::Relaxed) {
            return;
        }
        let name = layout_name(layout);
        common::log::info!(
            "{}: the standard header layout did not fit the served headers; read them with the '{}' layout \
             by structural fallback (header_layout_fallback_families). Pin it with \"header_layout\": \"{}\" \
             in the coin's protocol object.",
            self.ticker,
            name,
            name
        );
    }
}

/// Why a fallback-aware read failed.
#[derive(Debug)]
pub enum FallbackReadError<E> {
    /// The standard read failed and no alternative consumed the bytes exactly (or the fallback was
    /// off): the error of the standard read.
    Rejected(E),
    /// More than one alternative layout consumed the bytes exactly; the operator resolves it by
    /// pinning the coin with `header_layout` (CRD ch.37 R37.5.9e).
    Ambiguous(String),
}

/// The name of a layout of [`FALLBACK_CASCADE`] in the texts of the fallback: its names, of which each
/// of those layouts has one.
fn layout_name(layout: &dyn HeaderLayout) -> String { layout.names().join("/") }

/// Runs `read` with `standard` and, only when that fails, with every layout of [`FALLBACK_CASCADE`],
/// accepting the result only if exactly one alternative consumed the bytes exactly. With `fallback`
/// `None`, or when no alternative fits, the error of the standard read is returned; when two fit the
/// read is [`FallbackReadError::Ambiguous`]. The fallback never runs when the standard read succeeded.
pub(crate) fn read_with_fallback<T, E>(
    standard: &'static dyn HeaderLayout,
    fallback: Option<&HeaderLayoutFallback>,
    read: impl Fn(&'static dyn HeaderLayout) -> Result<T, E>,
) -> Result<T, FallbackReadError<E>> {
    let original = match read(standard) {
        Ok(parsed) => return Ok(parsed),
        Err(e) => e,
    };
    let Some(fallback) = fallback else {
        return Err(FallbackReadError::Rejected(original));
    };
    let mut fits: Vec<(&'static dyn HeaderLayout, T)> = FALLBACK_CASCADE
        .into_iter()
        .filter_map(|layout| read(layout).ok().map(|parsed| (layout, parsed)))
        .collect();
    match fits.len() {
        0 => Err(FallbackReadError::Rejected(original)),
        1 => {
            let (layout, parsed) = fits.remove(0);
            fallback.chosen(layout);
            Ok(parsed)
        },
        _ => Err(FallbackReadError::Ambiguous(format!(
            "{}: the served headers consume exactly under both the '{}' and '{}' layouts; \
             pin the coin with \"header_layout\"",
            fallback.ticker,
            layout_name(fits[0].0),
            layout_name(fits[1].0)
        ))),
    }
}

impl<E> FallbackReadError<E> {
    /// The text of the failure: `describe` renders the error of the standard read, the ambiguity
    /// already carries its own reason.
    pub(crate) fn reason(self, describe: impl FnOnce(E) -> String) -> String {
        match self {
            FallbackReadError::Rejected(e) => describe(e),
            FallbackReadError::Ambiguous(reason) => reason,
        }
    }
}

/// How one coin reads served header bytes on every path (CRD ch.37 R37.5.1a, R37.5.9a, R37.5.9e):
/// one layout per coin, plus the structural fallback when the coin has no `header_layout` key and
/// its family is in the node switch. Cheap to clone; the clones of one coin share its
/// once-per-activation log flag.
#[derive(Clone, Debug)]
pub struct HeaderReadPolicy {
    layout: &'static dyn HeaderLayout,
    fallback: Option<HeaderLayoutFallback>,
    /// Set once a median-time-past list was read by size (CRD ch.37 R37.5.10e), so the info line is
    /// logged once per coin per activation.
    time_only_logged: Arc<AtomicBool>,
    /// For an entry with neither header key whose layout is the default: the coin's ticker and the flag
    /// set once the missing-key line of CRD ch.37 R37.5.14d was logged for it. `None` otherwise.
    missing_key: Option<(String, Arc<AtomicBool>)>,
}

impl HeaderReadPolicy {
    /// The policy of `conf`'s coin, resolving its one layout in this order: the `header_layout` key
    /// (never the fallback); else the family reader of `chain_variant`; else the protocol-type
    /// reader (Qtum for QTUM and QRC20 coins, a documented divergence from R37.5.1 that the
    /// maintainer keeps); else the standard reader.
    pub(crate) fn for_conf(conf: &UtxoCoinConf) -> Self {
        Self::for_keys(&HeaderKeys::of_conf(conf), LogFlags {
            fallback: conf.header_layout_fallback_logged.clone(),
            time_only: conf.header_time_only_logged.clone(),
            missing_key: conf.header_layout_missing_key_logged.clone(),
        })
    }

    /// [`Self::for_conf`] for the keys `keys`, logging through the flags `flags`.
    pub(crate) fn for_keys(keys: &HeaderKeys<'_>, flags: LogFlags) -> Self {
        let layout = match (keys.header_layout, keys.chain_variant) {
            (Some(layout), _) => layout,
            (None, Some(value)) => value.layout,
            (None, None) => keys.protocol_header_reader,
        };
        let without_keys = keys.header_layout.is_none() && keys.chain_variant.is_none();
        let missing_key = (without_keys && layout == header_layouts::default_layout())
            .then(|| (keys.ticker.to_owned(), flags.missing_key));
        HeaderReadPolicy {
            layout,
            fallback: HeaderLayoutFallback::for_keys(keys, flags.fallback),
            time_only_logged: flags.time_only,
            missing_key,
        }
    }

    /// Reads with `layout` only: no fallback.
    pub(crate) fn with_layout(layout: &'static dyn HeaderLayout) -> Self {
        HeaderReadPolicy {
            layout,
            fallback: None,
            time_only_logged: Arc::new(AtomicBool::new(false)),
            missing_key: None,
        }
    }

    /// Reads with the default layout only: no pinned layout, no fallback.
    pub fn standard() -> Self { Self::with_layout(header_layouts::default_layout()) }

    /// The layout this policy reads first.
    pub(crate) fn layout(&self) -> &'static dyn HeaderLayout { self.layout }

    /// Whether this policy falls back to other layouts when the first does not fit.
    #[cfg(test)]
    pub(crate) fn falls_back(&self) -> bool { self.fallback.is_some() }

    /// Records that the median-time-past list of `ticker` was read by step 2 or step 3 of CRD ch.37
    /// R37.5.10a; logs once per coin per activation, at `info` and no higher.
    pub(crate) fn time_only_chosen(&self, ticker: &str, step: TimeOnlyStep) {
        if self.time_only_logged.swap(true, Ordering::Relaxed) {
            return;
        }
        let how = match step {
            TimeOnlyStep::EvenSplit { stride } => format!("step 2, the list split at a stride of {stride} bytes"),
            TimeOnlyStep::Individual => "step 3, each header fetched on its own".to_owned(),
        };
        common::log::info!(
            "{ticker}: the median-time-past headers were read by their size ({how}), not by a layout of the \
             coin file."
        );
    }

    /// Reads the median-time-past window of the coin, `count` consecutive headers from `start_height`, as
    /// [`Self::read_list`] does, fallback included. When this policy's own layout read the window, its
    /// headers, the newest of the chain, decide the missing-key line of CRD ch.37 R37.5.14d (see
    /// [`Self::window_read`]); a window the structural fallback read gets only the fallback's line.
    pub(crate) fn read_window(
        &self,
        bytes: &[u8],
        count: usize,
        start_height: u64,
    ) -> Result<Vec<BlockHeader>, FallbackReadError<serialization::Error>> {
        let own_read = Cell::new(false);
        let headers = read_with_fallback(self.layout, self.fallback.as_ref(), |layout| {
            let read = chain::read_header_list(layout, bytes, count, start_height);
            if read.is_ok() && layout == self.layout {
                own_read.set(true);
            }
            read
        })?;
        if own_read.get() {
            self.window_read(&headers);
        }
        Ok(headers)
    }

    /// Records that the median-time-past window of the coin was read by this policy's own layout read as
    /// `headers`, the newest headers of the chain; for an entry with neither header key whose layout is the
    /// default, logs the missing-key line of CRD ch.37 R37.5.14d once per coin per activation, at `info`,
    /// when a header of the window was read in a form other than the standard 80-byte header. It changes
    /// no read.
    fn window_read(&self, headers: &[BlockHeader]) {
        let Some((ticker, logged)) = &self.missing_key else {
            return;
        };
        let Some(line) = missing_key_line(ticker, headers) else {
            return;
        };
        if logged.swap(true, Ordering::Relaxed) {
            return;
        }
        common::log::info!("{line}");
    }

    /// Reads one header, the block at `height`, from exactly the bytes served for it.
    pub fn read_header(
        &self,
        bytes: &[u8],
        height: u64,
    ) -> Result<BlockHeader, FallbackReadError<serialization::Error>> {
        read_with_fallback(self.layout, self.fallback.as_ref(), |layout| {
            chain::read_header(layout, bytes, height)
        })
    }

    /// Reads `count` consecutive headers, the first the block at `start_height`, from exactly the bytes
    /// served for them.
    pub fn read_list(
        &self,
        bytes: &[u8],
        count: usize,
        start_height: u64,
    ) -> Result<Vec<BlockHeader>, FallbackReadError<serialization::Error>> {
        read_with_fallback(self.layout, self.fallback.as_ref(), |layout| {
            chain::read_header_list(layout, bytes, count, start_height)
        })
    }
}

/// The log flags of one coin, shared by the clones of its [`HeaderReadPolicy`]: each line is logged once
/// per coin per activation.
#[derive(Clone, Debug, Default)]
pub(crate) struct LogFlags {
    /// The line of the structural fallback (CRD ch.37 R37.5.9e).
    pub(crate) fallback: Arc<AtomicBool>,
    /// The line of the time-only read (CRD ch.37 R37.5.10e).
    pub(crate) time_only: Arc<AtomicBool>,
    /// The missing-key line (CRD ch.37 R37.5.14d).
    pub(crate) missing_key: Arc<AtomicBool>,
}

/// The `header_layout` values the missing-key line names, in the order they are tried, each with the
/// forms its layout reads (CRD ch.37 R37.5.14, R37.5.14d). The first value whose layout reads every form
/// of the window is named.
const MISSING_KEY_VALUES: [(&str, &[HeaderForm]); 5] = [
    ("auxpow", &[HeaderForm::Standard, HeaderForm::MergedMining]),
    ("equihash", &[HeaderForm::Equihash]),
    ("firo", &[HeaderForm::Standard, HeaderForm::Firo]),
    ("flux", &[HeaderForm::ProofOfNode, HeaderForm::Equihash]),
    ("RVN", &[HeaderForm::Standard, HeaderForm::Kawpow]),
];

/// The missing-key line of CRD ch.37 R37.5.14d for the window `headers` of `ticker`, read by the default
/// layout, or `None` when every header of the window was read as a standard 80-byte header.
pub(crate) fn missing_key_line(ticker: &str, headers: &[BlockHeader]) -> Option<String> {
    let forms: BTreeSet<HeaderForm> = headers
        .iter()
        .map(|header| header_layouts::form_read_by_default(&header.raw()))
        .collect();
    if forms.iter().all(|form| *form == HeaderForm::Standard) {
        return None;
    }
    let value = MISSING_KEY_VALUES
        .iter()
        .find(|(_, reads)| forms.iter().all(|form| reads.contains(form)))
        .map(|(value, _)| *value);
    let names: Vec<&str> = forms.iter().map(|form| form.name()).collect();
    let named = match names.split_last() {
        Some((last, [])) => format!("{last} form"),
        Some((last, rest)) => format!("{} and {last} forms", rest.join(", ")),
        None => String::new(),
    };
    Some(match value {
        Some("RVN") => format!(
            "{ticker}: the coin entry has no header key, and the newest headers of the chain are read in the \
             {named} by their version value. Add \"header_layout\": \"RVN\" to the coin's protocol object; if \
             the chain's KawPoW headers also carry version values other than 0x30000000, add \
             \"header_layout\": \"kawpow\" instead."
        ),
        Some(value) => format!(
            "{ticker}: the coin entry has no header key, and the newest headers of the chain are read in the \
             {named} by their version value. Add \"header_layout\": \"{value}\" to the coin's protocol object."
        ),
        None => format!(
            "{ticker}: the coin entry has no header key, and the newest headers of the chain are read in the \
             {named} by their version value; no single \"header_layout\" value reads all of them."
        ),
    })
}
