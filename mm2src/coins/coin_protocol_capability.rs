//! Capability words in coin protocol information (CRD chapter 59, §59.4A).
//!
//! A coin's protocol information is the opaque byte string it publishes in `MakerOrderCreated`,
//! `TakerRequest`, `MakerReserved` and the side channel of a synchronization answer. A coin that
//! needs its counterparty to have a capability appends a **capability word** to its *first value*
//! (the bytes it sends without the word): one MessagePack map with string keys and `true` values.
//!
//! Public exports:
//!
//! - [`CAPABILITY_TX_V6`], [`CAPABILITY_SIGHASH_SUFFIX`], [`CAPABILITY_MAKER_LOCK_MULTIPLIED`] and
//!   [`CAPABILITY_SWAP_V2_1`], the keys in use (R59.4A.4);
//! - [`append_capability_word`], the writer (R59.4A.1), and [`add_capability`], which merges one key
//!   into the word a value already carries;
//! - [`declared_capabilities`], [`DeclaredCapabilities`] and [`declares_capability`], the fail-closed
//!   reader (R59.4A.2);
//! - [`missing_capabilities`], the keys of a required set that a value does not declare (§59.4C,
//!   R59.4C.2);
//! - [`required_counterparty_capabilities`], [`required_counterparty_capabilities_now`] and
//!   [`required_capabilities_from_conf`], the required set of a coin (R59.4C.1): from the activated
//!   coin when the coin is activated, and from its configuration entry otherwise.
//!
//! The layout is a wire format that deployed peers read; the bytes of the first value are never
//! changed, and every reader of the first value ignores what follows it (R59.4A.3).
//!
//! The reader skips the first value with the bounds check of CRD ch.28 R16a
//! ([`common::msgpack_bounds`]) and reads the word with the same discipline: every length and count
//! is checked against the bytes that are actually present before it is used, and nothing is
//! allocated from it. Any failure yields "nothing declared"; it is never an error and never a
//! panic.

use crate::utxo::utxo_common;
use crate::z_coin;
use crate::{coin_conf, CoinProtocol, CoinsContext, MmCoinEnum};
use common::msgpack_bounds::check_msgpack_bounds;
use common::now_ms;
use mm2_core::mm_ctx::MmArc;
use serde_json::Value as Json;
use std::collections::BTreeSet;

/// Capability key: this node builds and spends the version-6 transaction format of the Ironwood
/// upgrade (CRD ch.59 R59.4A.4; the rule that requires it is bound in ch.39).
pub const CAPABILITY_TX_V6: &str = "tx_v6";

/// Capability key: this node signs every spend of the coin with the coin's configured sighash suffix
/// (CRD ch.59 R59.4A.4; the rule that requires it is bound in ch.61 R61.5A). BC2 swaps require a
/// counterparty that signs with the suffix.
pub const CAPABILITY_SIGHASH_SUFFIX: &str = "sighash_suffix";

/// Capability key: this node builds the block lock of a Tendermint maker payment from the multiplied maker lock and
/// requires at least that lock from a maker payment it validates, when both sides of the swap declare the key for the
/// maker coin (CRD ch.18 R18.11.79 -- R18.11.84). The saved `Started` member of the swap has the same name.
pub const CAPABILITY_MAKER_LOCK_MULTIPLIED: &str = "maker_lock_multiplied";

/// Capability key: this node runs a version-two swap with the coin (the maintainer's decision of
/// 2026-12-28 under CRD ch.13 §13.7B). It is declared by the order-match layer, not by the coin, and it
/// makes no acceptance check decline anything: a peer that lacks it is matched for the legacy swap.
pub const CAPABILITY_SWAP_V2_1: &str = "swap_v2_1";

/// MessagePack marker of nil, the first value of a coin whose protocol information is otherwise empty
/// when it carries a word (see [`add_capability`]).
const MARKER_NIL: u8 = 0xc0;

/// The shortest gap between two warnings about declined counterparties (CRD ch.61 R61.5A.5).
pub(crate) const DECLINE_WARNING_INTERVAL_SECS: u64 = 3_600;

/// The log lines of one decline.
#[derive(Debug, Eq, PartialEq)]
pub(crate) struct DeclineLines {
    /// One per decline.
    pub(crate) debug: String,
    /// At most one per log per [`DECLINE_WARNING_INTERVAL_SECS`], with the number of declines since the
    /// previous warning (this one included).
    pub(crate) warning: Option<String>,
}

/// Rate-limit state of the declined-counterparty warning of one coin (CRD ch.61 R61.5A.5). The clock is
/// injected so the limit is testable; the caller supplies the wording.
#[derive(Debug, Default)]
pub(crate) struct DeclineLog {
    declined_since_warning: u64,
    last_warning_sec: Option<u64>,
}

impl DeclineLog {
    /// Records one decline at `now_sec`. `debug` is the line of this decline; `warning` builds the warning
    /// from the number of declines since the previous one and is called only when a warning is due.
    pub(crate) fn record(&mut self, debug: String, warning: impl FnOnce(u64) -> String, now_sec: u64) -> DeclineLines {
        self.declined_since_warning += 1;
        let due = self.last_warning_sec.map_or(true, |last| {
            now_sec.saturating_sub(last) >= DECLINE_WARNING_INTERVAL_SECS
        });
        let warning = due.then(|| {
            let declined = std::mem::take(&mut self.declined_since_warning);
            self.last_warning_sec = Some(now_sec);
            warning(declined)
        });
        DeclineLines { debug, warning }
    }
}

/// MessagePack marker of `true`, the only value that declares a capability.
const MARKER_TRUE: u8 = 0xc3;

/// The capabilities that a protocol-information value declares (R59.4A.2). Empty when nothing is
/// declared, which is also the result of every malformed input.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct DeclaredCapabilities {
    keys: BTreeSet<String>,
}

impl DeclaredCapabilities {
    /// Whether `key` is declared (present in the word with the value `true`).
    pub fn declares(&self, key: &str) -> bool { self.keys.contains(key) }

    /// Whether nothing is declared.
    pub fn is_empty(&self) -> bool { self.keys.is_empty() }
}

/// Appends the capability word for `keys` to `first_value` (R59.4A.1).
///
/// The word is one MessagePack map `{key: true, ...}` with the keys in ascending byte order and
/// without duplicates, so the same set always gives the same bytes. An empty `keys` returns
/// `first_value` unchanged: no empty map is written.
pub fn append_capability_word(first_value: Vec<u8>, keys: &[&str]) -> Vec<u8> {
    let sorted: BTreeSet<&str> = keys.iter().copied().collect();
    if sorted.is_empty() {
        return first_value;
    }
    let mut out = first_value;
    push_map_header(&mut out, sorted.len());
    for key in sorted {
        push_str(&mut out, key);
        out.push(MARKER_TRUE);
    }
    out
}

/// Adds `key` to the capability word of the protocol information `info` (R59.4A.1).
///
/// - A non-empty `info` keeps its first value byte for byte. The word that follows it, if any, is
///   replaced by one word with the keys it declared and `key`, in ascending byte order, so a value
///   always carries one word.
/// - An empty `info` (a coin that publishes nothing, such as an EVM coin, R59.4.7 item 1) gets the
///   MessagePack nil as its first value, because a reader skips one value before the word (R59.4A.2).
/// - An `info` whose first value cannot be skipped is returned unchanged: it declares nothing.
pub fn add_capability(info: Vec<u8>, key: &str) -> Vec<u8> {
    if info.is_empty() {
        return append_capability_word(vec![MARKER_NIL], &[key]);
    }
    let Some(end) = skip_value(&info, 0) else {
        return info;
    };
    let declared = declared_capabilities(Some(&info));
    let mut keys: Vec<&str> = declared.keys.iter().map(String::as_str).collect();
    keys.push(key);
    append_capability_word(info[..end].to_vec(), &keys)
}

fn push_map_header(out: &mut Vec<u8>, len: usize) {
    if let Ok(len) = u8::try_from(len) {
        if len <= 0x0f {
            out.push(0x80 | len);
            return;
        }
    }
    if let Ok(len) = u16::try_from(len) {
        out.push(0xde);
        out.extend_from_slice(&len.to_be_bytes());
    } else {
        // A map of more than u32::MAX keys is not representable; the key set is a constant list in practice.
        out.push(0xdf);
        out.extend_from_slice(&u32::try_from(len).unwrap_or(u32::MAX).to_be_bytes());
    }
}

fn push_str(out: &mut Vec<u8>, s: &str) {
    let len = s.len();
    if len <= 0x1f {
        out.push(0xa0 | len as u8);
    } else if let Ok(len) = u8::try_from(len) {
        out.push(0xd9);
        out.push(len);
    } else if let Ok(len) = u16::try_from(len) {
        out.push(0xda);
        out.extend_from_slice(&len.to_be_bytes());
    } else {
        out.push(0xdb);
        out.extend_from_slice(&u32::try_from(len).unwrap_or(u32::MAX).to_be_bytes());
    }
    out.extend_from_slice(s.as_bytes());
}

/// Whether `info` declares `key`. Has the shape of `MmCoin::is_coin_protocol_supported`, so a coin
/// that requires a capability can call it from its acceptance check (R59.4A.5). Fail-closed.
pub fn declares_capability(info: &Option<Vec<u8>>, key: &str) -> bool {
    declared_capabilities(info.as_deref()).declares(key)
}

/// The lock choice of a swap at its start (CRD ch.18 R18.11.81): `true` (multiplied) exactly when the maker coin is a
/// Tendermint platform coin or token and both `request_info` and `reserved_info` declare
/// [`CAPABILITY_MAKER_LOCK_MULTIPLIED`]. They are the maker coin's member of the `TakerRequest` and of the
/// `MakerReserved` of the match; no other value is read. In every other case, a maker coin of another family
/// included, the choice is base (`false`).
pub fn maker_lock_is_multiplied(
    maker_coin: &MmCoinEnum,
    request_info: &Option<Vec<u8>>,
    reserved_info: &Option<Vec<u8>>,
) -> bool {
    matches!(
        maker_coin,
        MmCoinEnum::TendermintCoin(_) | MmCoinEnum::TendermintToken(_)
    ) && declares_capability(request_info, CAPABILITY_MAKER_LOCK_MULTIPLIED)
        && declares_capability(reserved_info, CAPABILITY_MAKER_LOCK_MULTIPLIED)
}

/// The keys of `required` that `info` does not declare, in the order of `required` (CRD ch.59 R59.4C.2).
///
/// `info` is read as [`declared_capabilities`] reads it, so the result fails closed: absent, empty or
/// malformed information declares nothing and every required key is missing. An empty `required` is
/// never missing anything, whatever `info` holds. A coin's acceptance check and the order book's
/// presentation both decide through this function, so they cannot disagree (R59.4C.1).
pub fn missing_capabilities(required: &[&'static str], info: Option<&[u8]>) -> Vec<&'static str> {
    if required.is_empty() {
        return Vec::new();
    }
    let declared = declared_capabilities(info);
    required.iter().copied().filter(|key| !declared.declares(key)).collect()
}

/// The required set of the coin `ticker` at this moment (CRD ch.59 R59.4C.1): the capability keys whose
/// absence makes the coin's acceptance check decline a counterparty.
///
/// It is read from the activated coin when the coin is activated
/// ([`crate::MmCoin::required_counterparty_capabilities`]), and from the coin's configuration entry
/// otherwise ([`required_capabilities_from_conf`]). Reading it has no side effect and writes no log line.
pub async fn required_counterparty_capabilities(ctx: &MmArc, ticker: &str) -> Vec<&'static str> {
    let activated = match CoinsContext::from_ctx(ctx) {
        Ok(coins_ctx) => coins_ctx.coins.lock().await.active().get(ticker).cloned(),
        Err(_) => None,
    };
    required_of(ctx, ticker, activated)
}

/// As [`required_counterparty_capabilities`], for a caller that cannot wait. When the registry of activated
/// coins is in use by another task at that instant, the set is read from the configuration entry, which
/// gives the same set unless the requirement rests on a fact only the activated coin knows (an Ironwood
/// height discovered at run time).
pub fn required_counterparty_capabilities_now(ctx: &MmArc, ticker: &str) -> Vec<&'static str> {
    let activated = match CoinsContext::from_ctx(ctx) {
        Ok(coins_ctx) => coins_ctx
            .coins
            .try_lock()
            .and_then(|coins| coins.active().get(ticker).cloned()),
        Err(_) => None,
    };
    required_of(ctx, ticker, activated)
}

fn required_of(ctx: &MmArc, ticker: &str, activated: Option<MmCoinEnum>) -> Vec<&'static str> {
    match activated {
        Some(coin) => coin.required_counterparty_capabilities(),
        None => required_capabilities_from_conf(&coin_conf(ctx, ticker), ticker, now_ms() / 1000),
    }
}

/// The required set of a coin that is not activated, from its configuration entry `conf` as of `now_sec`
/// (CRD ch.59 R59.4C.1), by the rules the activated coin applies:
///
/// - a shielded coin: `tx_v6` while the window of CRD ch.39 R39.6.4f(b) is open for the
///   `consensus_params` of the entry and its switch is on;
/// - a UTXO-family coin, shielded coins included: `sighash_suffix` when the entry sets a non-zero
///   `sighash_suffix` and `require_suffix_counterparty` is not `false` (CRD ch.61 R61.5A.2);
/// - every other coin, and an entry that is absent or whose protocol does not parse: nothing.
pub fn required_capabilities_from_conf(conf: &Json, ticker: &str, now_sec: u64) -> Vec<&'static str> {
    let Ok(protocol) = CoinProtocol::from_conf_json(conf["protocol"].clone()) else {
        return Vec::new();
    };
    match protocol {
        CoinProtocol::ZHTLC(protocol_info) => {
            let mut required = utxo_common::required_capabilities_from_conf(conf);
            required.extend(z_coin::v6_required_capabilities_from_params(
                &protocol_info.consensus_params,
                ticker,
                now_sec,
            ));
            required
        },
        CoinProtocol::UTXO | CoinProtocol::QTUM | CoinProtocol::BCH { .. } | CoinProtocol::QRC20 { .. } => {
            utxo_common::required_capabilities_from_conf(conf)
        },
        _ => Vec::new(),
    }
}

/// Reads the capability word of a protocol-information value (R59.4A.2).
///
/// 1. Skips exactly one complete MessagePack value from the start, whatever its type.
/// 2. Decodes the next value as a map with string keys.
/// 3. A key is declared exactly when its value is the boolean `true`.
///
/// Nothing is declared when `info` is absent or empty, when the first value is truncated or
/// malformed, when nothing follows it, or when what follows is not a map with string keys (or is
/// truncated). A `false` or non-boolean value does not declare; unknown keys and bytes after the
/// word are ignored. The result never fails: malformed input is "nothing declared".
pub fn declared_capabilities(info: Option<&[u8]>) -> DeclaredCapabilities {
    info.and_then(read_word).unwrap_or_default()
}

/// How a protocol-information value stands with respect to the capability word, for a coin that
/// logs why it declined a counterparty (CRD ch.39 R39.6.4f(d)). The reader above yields "nothing
/// declared" for every one of these; this tells them apart without changing it.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum CapabilityWordStatus {
    /// The information is absent or empty, or nothing follows its first value.
    NoWord,
    /// The first value cannot be skipped, or what follows it is not a well-formed word.
    Malformed,
    /// A well-formed word; it declares whatever the reader finds in it.
    WellFormed(DeclaredCapabilities),
}

/// Classifies `info` as [`CapabilityWordStatus`]. Reads exactly as [`declared_capabilities`] does.
pub(crate) fn classify_capability_word(info: Option<&[u8]>) -> CapabilityWordStatus {
    let Some(bytes) = info.filter(|bytes| !bytes.is_empty()) else {
        return CapabilityWordStatus::NoWord;
    };
    match skip_value(bytes, 0) {
        None => CapabilityWordStatus::Malformed,
        Some(end) if end >= bytes.len() => CapabilityWordStatus::NoWord,
        Some(_) => read_word(bytes).map_or(CapabilityWordStatus::Malformed, CapabilityWordStatus::WellFormed),
    }
}

fn read_word(bytes: &[u8]) -> Option<DeclaredCapabilities> {
    let mut pos = skip_value(bytes, 0)?;
    let entries = read_map_header(bytes, &mut pos)?;
    let mut keys = BTreeSet::new();
    for _ in 0..entries {
        let key = read_str(bytes, &mut pos)?;
        if *bytes.get(pos)? == MARKER_TRUE {
            pos += 1;
            keys.insert(key.to_owned());
        } else {
            pos = skip_value(bytes, pos)?;
        }
    }
    Some(DeclaredCapabilities { keys })
}

/// Reads `n` big-endian bytes at `*pos` and advances `*pos`.
fn read_be(bytes: &[u8], pos: &mut usize, n: usize) -> Option<u64> {
    let end = pos.checked_add(n)?;
    let value = bytes
        .get(*pos..end)?
        .iter()
        .fold(0u64, |acc, byte| (acc << 8) | u64::from(*byte));
    *pos = end;
    Some(value)
}

/// Reads a map header at `*pos` and returns the entry count. The count is accepted only if the
/// remaining bytes can hold that many entries (at least two bytes each).
fn read_map_header(bytes: &[u8], pos: &mut usize) -> Option<u64> {
    let marker = *bytes.get(*pos)?;
    *pos += 1;
    let entries = match marker {
        0x80..=0x8f => u64::from(marker & 0x0f),
        0xde => read_be(bytes, pos, 2)?,
        0xdf => read_be(bytes, pos, 4)?,
        _ => return None,
    };
    fits(bytes, *pos, entries.checked_mul(2)?).then_some(entries)
}

/// Reads a string at `*pos` (fixstr, str8, str16 or str32) and returns it. A key that is not valid
/// UTF-8 is malformed.
fn read_str<'a>(bytes: &'a [u8], pos: &mut usize) -> Option<&'a str> {
    let marker = *bytes.get(*pos)?;
    *pos += 1;
    let len = match marker {
        0xa0..=0xbf => u64::from(marker & 0x1f),
        0xd9 => read_be(bytes, pos, 1)?,
        0xda => read_be(bytes, pos, 2)?,
        0xdb => read_be(bytes, pos, 4)?,
        _ => return None,
    };
    if !fits(bytes, *pos, len) {
        return None;
    }
    // `fits` guarantees `len` is at most the remaining byte count, so it fits in `usize`.
    let end = *pos + len as usize;
    let s = std::str::from_utf8(&bytes[*pos..end]).ok()?;
    *pos = end;
    Some(s)
}

/// Whether `count` more bytes are present from `pos`.
fn fits(bytes: &[u8], pos: usize, count: u64) -> bool { count <= (bytes.len().saturating_sub(pos)) as u64 }

/// Skips exactly one complete MessagePack value that starts at `start` and returns the offset after
/// it, or `None` if the value is truncated, malformed or outside the bounds of CRD ch.28 R16a
/// (R59.4A.2 step 1). The walk is the shared one of [`common::msgpack_bounds`].
pub(crate) fn skip_value(bytes: &[u8], start: usize) -> Option<usize> {
    let rest = bytes.get(start..)?;
    check_msgpack_bounds(rest).ok().map(|len| start + len)
}

#[cfg(test)]
mod tests {
    use super::*;
    use common::msgpack_bounds::MAX_PEER_NESTING;

    fn with_word(first: &[u8], word: &[u8]) -> Vec<u8> { [first, word].concat() }

    fn declared(info: &[u8]) -> bool { declared_capabilities(Some(info)).declares(CAPABILITY_TX_V6) }

    /// The word `{"tx_v6": true}`.
    fn tx_v6_word() -> Vec<u8> { append_capability_word(Vec::new(), &[CAPABILITY_TX_V6]) }

    /// Real encodings of a UTXO address format, the first value of a UTXO coin.
    fn address_formats() -> Vec<Vec<u8>> {
        use keys::AddressFormat;
        [
            AddressFormat::Standard,
            AddressFormat::Segwit,
            AddressFormat::CashAddress {
                network: "bitcoincash".to_owned(),
                pub_addr_prefix: 0,
                p2sh_addr_prefix: 5,
            },
        ]
        .iter()
        .map(|format| rmp_serde::to_vec(format).unwrap())
        .collect()
    }

    #[test]
    fn t14_a_writer_one_key_is_the_fixed_bytes() {
        // map(1), str(5) "tx_v6", true
        let expected = [0x81, 0xa5, b't', b'x', b'_', b'v', b'6', 0xc3];
        assert_eq!(tx_v6_word(), expected);
    }

    #[test]
    fn t14_a_writer_two_keys_are_in_ascending_byte_order() {
        let expected = [0x82, 0xa1, b'a', 0xc3, 0xa5, b't', b'x', b'_', b'v', b'6', 0xc3];
        assert_eq!(append_capability_word(Vec::new(), &[CAPABILITY_TX_V6, "a"]), expected);
        assert_eq!(append_capability_word(Vec::new(), &["a", CAPABILITY_TX_V6]), expected);
    }

    #[test]
    fn t14_a_writer_drops_duplicates_and_matches_a_serializer() {
        let word = append_capability_word(Vec::new(), &["b", "a", "b"]);
        let expected: std::collections::BTreeMap<&str, bool> = [("a", true), ("b", true)].into_iter().collect();
        assert_eq!(word, rmp_serde::to_vec(&expected).unwrap());
    }

    #[test]
    fn t14_a_writer_keeps_the_first_value_bytes_first_and_unchanged() {
        for first in address_formats() {
            let out = append_capability_word(first.clone(), &[CAPABILITY_TX_V6]);
            assert_eq!(&out[..first.len()], first.as_slice());
            assert_eq!(&out[first.len()..], tx_v6_word().as_slice());
        }
    }

    #[test]
    fn t14_a_writer_without_keys_returns_the_first_value_unchanged() {
        let first = address_formats().remove(0);
        assert_eq!(append_capability_word(first.clone(), &[]), first);
        assert_eq!(append_capability_word(Vec::new(), &[]), Vec::<u8>::new());
    }

    #[test]
    fn t14_a_writer_long_key_set_uses_the_wider_headers() {
        let long_key = "k".repeat(40);
        let word = append_capability_word(Vec::new(), &[&long_key]);
        assert_eq!(&word[..4], &[0x81, 0xd9, 40, b'k']);
        let many: Vec<String> = (0..20).map(|i| format!("key{i:02}")).collect();
        let refs: Vec<&str> = many.iter().map(String::as_str).collect();
        let word = append_capability_word(Vec::new(), &refs);
        assert_eq!(&word[..3], &[0xde, 0, 20]);
        let read = declared_capabilities(Some(&with_word(&[0x01], &word)));
        assert!(refs.iter().all(|key| read.declares(key)));
        assert!(declared_capabilities(Some(&with_word(
            &[0x01],
            &append_capability_word(Vec::new(), &[&long_key])
        )))
        .declares(&long_key));
    }

    #[test]
    fn t14_classifier_tells_the_three_causes_apart() {
        let first = address_formats().remove(0);
        assert_eq!(classify_capability_word(None), CapabilityWordStatus::NoWord);
        assert_eq!(classify_capability_word(Some(&[])), CapabilityWordStatus::NoWord);
        assert_eq!(classify_capability_word(Some(&first)), CapabilityWordStatus::NoWord);
        // Something after the first value that is not a word, or a truncated word.
        assert_eq!(
            classify_capability_word(Some(&with_word(&first, &[0x01]))),
            CapabilityWordStatus::Malformed
        );
        let word = tx_v6_word();
        assert_eq!(
            classify_capability_word(Some(&with_word(&first, &word[..word.len() - 1]))),
            CapabilityWordStatus::Malformed
        );
        // A truncated first value.
        assert_eq!(
            classify_capability_word(Some(&[0xa5, b'a'])),
            CapabilityWordStatus::Malformed
        );
        // Well-formed words, with and without the key.
        match classify_capability_word(Some(&with_word(&first, &word))) {
            CapabilityWordStatus::WellFormed(declared) => assert!(declared.declares(CAPABILITY_TX_V6)),
            other => panic!("unexpected {other:?}"),
        }
        let false_word = [0x81, 0xa5, b't', b'x', b'_', b'v', b'6', 0xc2];
        match classify_capability_word(Some(&with_word(&first, &false_word))) {
            CapabilityWordStatus::WellFormed(declared) => assert!(!declared.declares(CAPABILITY_TX_V6)),
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn t14_b_reader_first_value_alone_declares_nothing() {
        for first in address_formats() {
            assert!(!declared(&first));
        }
    }

    #[test]
    fn t14_b_reader_first_value_followed_by_true_declares_it() {
        for first in address_formats() {
            let info = with_word(&first, &tx_v6_word());
            let read = declared_capabilities(Some(&info));
            assert!(read.declares(CAPABILITY_TX_V6));
            assert!(!read.declares("other"));
            assert!(declares_capability(&Some(info), CAPABILITY_TX_V6));
        }
    }

    #[test]
    fn t14_b_reader_false_declares_nothing() {
        let first = address_formats().remove(0);
        // map(1), "tx_v6", false
        let word = [0x81, 0xa5, b't', b'x', b'_', b'v', b'6', 0xc2];
        assert!(!declared(&with_word(&first, &word)));
    }

    #[test]
    fn t14_b_reader_bytes_that_are_not_a_map_declare_nothing() {
        let first = address_formats().remove(0);
        for not_a_map in [
            vec![0x01],
            vec![0xc3],
            vec![0x91, 0xc3],
            vec![0xa5, b't', b'x', b'_', b'v', b'6'],
            vec![0xc0],
            vec![0x00; 16],
        ] {
            assert!(!declared(&with_word(&first, &not_a_map)), "{not_a_map:?}");
        }
    }

    #[test]
    fn t14_b_reader_absent_and_empty_declare_nothing() {
        assert!(!declared_capabilities(None).declares(CAPABILITY_TX_V6));
        assert!(!declared_capabilities(Some(&[])).declares(CAPABILITY_TX_V6));
        assert!(declared_capabilities(None).is_empty());
        assert!(!declares_capability(&None, CAPABILITY_TX_V6));
        assert!(!declares_capability(&Some(Vec::new()), CAPABILITY_TX_V6));
    }

    #[test]
    fn t14_b_first_value_truncated_in_the_middle() {
        let cash = address_formats().remove(2);
        for cut in 0..cash.len() {
            assert_eq!(skip_value(&cash[..cut], 0), None, "cut {cut}");
            assert!(declared_capabilities(Some(&cash[..cut])).is_empty(), "cut {cut}");
            // The word right behind the cut value is not read as the word of a complete first value.
            assert!(!declared(&with_word(&cash[..cut], &tx_v6_word())), "cut {cut}");
        }
    }

    #[test]
    fn t14_b_word_truncated_in_the_middle() {
        let first = address_formats().remove(0);
        let word = tx_v6_word();
        for cut in 0..word.len() {
            assert!(!declared(&with_word(&first, &word[..cut])), "cut {cut}");
        }
    }

    #[test]
    fn t14_b_unknown_key_and_trailing_bytes_are_ignored() {
        let first = address_formats().remove(1);
        // map(2): "zz" -> 7, "tx_v6" -> true; then trailing bytes.
        let word = [
            0x82, 0xa2, b'z', b'z', 0x07, 0xa5, b't', b'x', b'_', b'v', b'6', 0xc3, 0xde, 0xad, 0xbe, 0xef,
        ];
        let read = declared_capabilities(Some(&with_word(&first, &word)));
        assert!(read.declares(CAPABILITY_TX_V6));
        assert!(!read.declares("zz"));
    }

    #[test]
    fn t14_b_unknown_key_with_a_nested_value_is_skipped() {
        let first = address_formats().remove(0);
        // map(2): "zz" -> [[1, {"a": 2}], "x"], "tx_v6" -> true
        let word = [
            0x82, 0xa2, b'z', b'z', 0x92, 0x92, 0x01, 0x81, 0xa1, b'a', 0x02, 0xa1, b'x', 0xa5, b't', b'x', b'_', b'v',
            b'6', 0xc3,
        ];
        assert!(declared(&with_word(&first, &word)));
    }

    #[test]
    fn t14_b_non_boolean_value_declares_nothing() {
        let first = address_formats().remove(0);
        for value in [vec![0x01], vec![0xc0], vec![0xa1, b't'], vec![0x91, 0xc3], vec![
            0xcc, 0x01,
        ]] {
            let mut word = vec![0x81, 0xa5, b't', b'x', b'_', b'v', b'6'];
            word.extend_from_slice(&value);
            assert!(!declared(&with_word(&first, &word)), "{value:?}");
        }
    }

    #[test]
    fn t14_b_key_twice_is_declared_when_any_occurrence_is_true() {
        let first = address_formats().remove(0);
        // map(2): "tx_v6" -> true, "tx_v6" -> false; and the reverse order.
        let true_then_false = [
            0x82, 0xa5, b't', b'x', b'_', b'v', b'6', 0xc3, 0xa5, b't', b'x', b'_', b'v', b'6', 0xc2,
        ];
        let false_then_true = [
            0x82, 0xa5, b't', b'x', b'_', b'v', b'6', 0xc2, 0xa5, b't', b'x', b'_', b'v', b'6', 0xc3,
        ];
        assert!(declared(&with_word(&first, &true_then_false)));
        assert!(declared(&with_word(&first, &false_then_true)));
    }

    #[test]
    fn t14_b_empty_map_as_the_word_declares_nothing() {
        let first = address_formats().remove(0);
        let read = declared_capabilities(Some(&with_word(&first, &[0x80])));
        assert!(read.is_empty());
        assert!(!read.declares(CAPABILITY_TX_V6));
    }

    #[test]
    fn t14_b_non_string_key_makes_the_word_malformed() {
        let first = address_formats().remove(0);
        // map(2): 1 -> true, "tx_v6" -> true
        let word = [0x82, 0x01, 0xc3, 0xa5, b't', b'x', b'_', b'v', b'6', 0xc3];
        assert!(!declared(&with_word(&first, &word)));
    }

    #[test]
    fn t14_b_key_that_is_not_utf8_makes_the_word_malformed() {
        let first = address_formats().remove(0);
        // map(2): "tx_v6" -> true, then a key of one invalid byte.
        let word = [0x82, 0xa5, b't', b'x', b'_', b'v', b'6', 0xc3, 0xa1, 0xff, 0xc3];
        assert!(!declared(&with_word(&first, &word)));
    }

    #[test]
    fn t14_b_first_value_kinds_are_skipped_whole_and_the_word_is_read() {
        let word = tx_v6_word();
        let firsts: Vec<(&str, Vec<u8>)> = vec![
            ("positive fixint", vec![0x2a]),
            ("negative fixint", vec![0xff]),
            ("uint64", rmp_serde::to_vec(&u64::MAX).unwrap()),
            ("int64", rmp_serde::to_vec(&i64::MIN).unwrap()),
            ("nil", vec![0xc0]),
            ("true", vec![0xc3]),
            ("float64", rmp_serde::to_vec(&1.5f64).unwrap()),
            ("string", rmp_serde::to_vec(&"a first value").unwrap()),
            ("bin8", vec![0xc4, 0x02, 0xaa, 0xbb]),
            ("bin16", [vec![0xc5, 0x01, 0x00], vec![7u8; 256]].concat()),
            ("nested array", rmp_serde::to_vec(&vec![vec![1u8, 2], vec![3]]).unwrap()),
            ("array16", [vec![0xdc, 0x00, 0x11], vec![1u8; 17]].concat()),
            (
                "map",
                rmp_serde::to_vec(&std::collections::BTreeMap::from([("k", vec![1u8, 2])])).unwrap(),
            ),
            ("map16", [vec![0xde, 0x00, 0x01, 0x01], vec![0x02]].concat()),
            ("fixext1", vec![0xd4, 0x05, 0x01]),
            ("fixext2", vec![0xd5, 0x05, 0x01, 0x02]),
            ("fixext4", [vec![0xd6, 0x05], vec![1u8; 4]].concat()),
            ("fixext8", [vec![0xd7, 0x05], vec![1u8; 8]].concat()),
            ("fixext16", [vec![0xd8, 0x05], vec![1u8; 16]].concat()),
            ("ext8", vec![0xc7, 0x03, 0x05, 0x01, 0x02, 0x03]),
            ("ext16", [vec![0xc8, 0x00, 0x02, 0x05], vec![1u8; 2]].concat()),
            (
                "ext32",
                [vec![0xc9, 0x00, 0x00, 0x00, 0x02, 0x05], vec![1u8; 2]].concat(),
            ),
        ];
        for (name, first) in firsts {
            assert_eq!(skip_value(&first, 0), Some(first.len()), "{name}");
            assert!(declared(&with_word(&first, &word)), "{name}");
        }
    }

    /// `levels` arrays nested into one another, the innermost holding one integer.
    fn nested_arrays(levels: usize) -> Vec<u8> {
        let mut out = vec![0x91; levels];
        out.push(0x01);
        out
    }

    #[test]
    fn t14_b_first_value_exactly_at_the_nesting_bound_is_skipped() {
        let first = nested_arrays(MAX_PEER_NESTING);
        assert_eq!(skip_value(&first, 0), Some(first.len()));
        assert!(declared(&with_word(&first, &tx_v6_word())));
    }

    #[test]
    fn t14_b_first_value_one_level_deeper_than_the_bound_declares_nothing() {
        let first = nested_arrays(MAX_PEER_NESTING + 1);
        assert_eq!(skip_value(&first, 0), None);
        assert!(!declared(&with_word(&first, &tx_v6_word())));
        // A much deeper value is rejected the same way.
        let deep = nested_arrays(1_000_000);
        assert_eq!(skip_value(&deep, 0), None);
        assert!(!declared(&with_word(&deep, &tx_v6_word())));
    }

    #[test]
    fn t14_b_maps_count_towards_the_nesting_bound() {
        // {"a": {"a": ... 1}}
        let level = [0x81, 0xa1, b'a'];
        let make = |levels: usize| {
            let mut out = Vec::new();
            for _ in 0..levels {
                out.extend_from_slice(&level);
            }
            out.push(0x01);
            out
        };
        assert!(skip_value(&make(MAX_PEER_NESTING), 0).is_some());
        assert_eq!(skip_value(&make(MAX_PEER_NESTING + 1), 0), None);
    }

    #[test]
    fn t14_b_bin32_declaring_more_than_is_present_declares_nothing() {
        // bin32 declares 0xFFFF_FFF0 bytes, three are present.
        let info = [vec![0xc6, 0xff, 0xff, 0xff, 0xf0, 1, 2, 3], tx_v6_word()].concat();
        assert!(!declared(&[&info[..8]].concat()));
        assert_eq!(skip_value(&info[..8], 0), None);
        assert!(!declared(&info));
    }

    #[test]
    fn t14_b_map32_declaring_more_entries_than_fit_declares_nothing() {
        // map32 declares 0xFFFF_FFFF entries, nothing follows the header.
        let info = [0xdf, 0xff, 0xff, 0xff, 0xff];
        assert_eq!(skip_value(&info, 0), None);
        let first = address_formats().remove(0);
        assert!(!declared(&with_word(&first, &info)));
        // The same as a first value, and as an array32 and a str32.
        assert!(!declared(&info));
        assert_eq!(skip_value(&[0xdd, 0xff, 0xff, 0xff, 0xff], 0), None);
        assert_eq!(skip_value(&[0xdb, 0xff, 0xff, 0xff, 0xff, b'a'], 0), None);
    }

    #[test]
    fn t14_b_reserved_marker_declares_nothing() {
        assert_eq!(skip_value(&[0xc1], 0), None);
        assert!(!declared(&with_word(&[0xc1], &tx_v6_word())));
        // Inside a container and inside the word.
        assert_eq!(skip_value(&[0x92, 0x01, 0xc1], 0), None);
        let first = address_formats().remove(0);
        let word = [0x81, 0xa5, b't', b'x', b'_', b'v', b'6', 0xc1];
        assert!(!declared(&with_word(&first, &word)));
    }

    #[test]
    fn t14_b_skip_returns_the_offset_after_one_value() {
        let bytes = [0x92, 0x01, 0xa1, b'x', 0x05, 0x06];
        assert_eq!(skip_value(&bytes, 0), Some(4));
        assert_eq!(skip_value(&bytes, 4), Some(5));
        assert_eq!(skip_value(&bytes, 6), None);
        assert_eq!(skip_value(&bytes, 100), None);
    }

    #[test]
    fn t14_b_every_prefix_of_a_value_is_truncated() {
        let value = rmp_serde::to_vec(&vec![("key", vec![1u8, 2, 3]), ("other", vec![])]).unwrap();
        assert_eq!(skip_value(&value, 0), Some(value.len()));
        for cut in 0..value.len() {
            assert_eq!(skip_value(&value[..cut], 0), None, "cut {cut}");
        }
    }

    #[test]
    fn t14_b_no_input_makes_the_reader_panic() {
        // Every two-byte and three-byte prefix pattern, as a first value and as a word.
        let word = tx_v6_word();
        for a in 0..=255u8 {
            for b in [0u8, 1, 0x7f, 0x80, 0xff] {
                for c in [0u8, 0xff] {
                    let bytes = [a, b, c];
                    let _ = declared_capabilities(Some(&bytes));
                    let _ = declared_capabilities(Some(&with_word(&bytes, &word)));
                    let _ = declared_capabilities(Some(&with_word(&[0x01], &bytes)));
                }
            }
        }
    }

    // --- (c) coins side: the acceptance check reads only the first value (R59.4A.3) ---

    #[cfg(not(target_arch = "wasm32"))]
    fn utxo_coin(is_segwit: bool) -> crate::utxo::utxo_standard::UtxoStandardCoin {
        use crate::utxo::rpc_clients::{NativeClient, NativeClientImpl, UtxoRpcClientEnum};
        use crate::utxo::utxo_tests::{utxo_coin_fields_for_test, utxo_coin_from_fields};
        use std::sync::Arc;

        let client = NativeClient(Arc::new(NativeClientImpl::default()));
        utxo_coin_from_fields(utxo_coin_fields_for_test(
            UtxoRpcClientEnum::Native(client),
            None,
            is_segwit,
        ))
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn t14_c_utxo_acceptance_check_gives_the_same_result_with_the_word() {
        use crate::utxo::utxo_common;

        for is_segwit in [false, true] {
            let coin = utxo_coin(is_segwit);
            for first in address_formats() {
                let without = utxo_common::is_coin_protocol_supported(&coin, &Some(first.clone()));
                let with = utxo_common::is_coin_protocol_supported(&coin, &Some(with_word(&first, &tx_v6_word())));
                assert!(without);
                assert_eq!(without, with);
            }
            // An unreadable first value is declined with and without the word.
            let garbage = vec![0xc1];
            assert!(!utxo_common::is_coin_protocol_supported(&coin, &Some(garbage.clone())));
            assert!(!utxo_common::is_coin_protocol_supported(
                &coin,
                &Some(with_word(&garbage, &tx_v6_word()))
            ));
            // Absent information is judged by the coin's own format, as before.
            assert_eq!(utxo_common::is_coin_protocol_supported(&coin, &None), !is_segwit);
        }
    }

    // --- (d) coins side: a coin that does not opt in sends exactly what it sent before (R59.4A.4) ---

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn t14_d_utxo_coin_protocol_info_is_the_encoded_address_format() {
        use crate::utxo::{utxo_common, UtxoCommonOps};

        for is_segwit in [false, true] {
            let coin = utxo_coin(is_segwit);
            let expected = rmp_serde::to_vec(coin.addr_format()).unwrap();
            assert_eq!(utxo_common::coin_protocol_info(&coin), expected);
            assert!(declared_capabilities(Some(&expected)).is_empty());
        }
    }

    #[test]
    fn t14_d_coin_of_another_family_publishes_nothing() {
        use crate::{MmCoin, TestCoin};

        assert_eq!(TestCoin::default().coin_protocol_info(), Vec::<u8>::new());
    }

    // --- the key `swap_v2_1` merged into the word (R59.4A.1, R59.4A.2) ---

    fn swap_v2_word() -> Vec<u8> {
        let mut word = vec![0x81, 0xa9];
        word.extend_from_slice(b"swap_v2_1");
        word.push(0xc3);
        word
    }

    #[test]
    fn swap_v2_1_after_a_first_value_alone_is_one_word() {
        for first in address_formats() {
            let info = add_capability(first.clone(), CAPABILITY_SWAP_V2_1);
            assert_eq!(info, with_word(&first, &swap_v2_word()));
            assert!(declares_capability(&Some(info.clone()), CAPABILITY_SWAP_V2_1));
            assert_eq!(add_capability(info.clone(), CAPABILITY_SWAP_V2_1), info, "added twice");
        }
    }

    #[test]
    fn swap_v2_1_is_merged_into_the_word_already_there_in_ascending_order() {
        let first = address_formats().remove(0);
        let cases: [(&[&str], &[&str]); 3] = [
            (&[CAPABILITY_SIGHASH_SUFFIX], &[
                CAPABILITY_SIGHASH_SUFFIX,
                CAPABILITY_SWAP_V2_1,
            ]),
            (&[CAPABILITY_TX_V6], &[CAPABILITY_SWAP_V2_1, CAPABILITY_TX_V6]),
            (&[CAPABILITY_TX_V6, CAPABILITY_SIGHASH_SUFFIX], &[
                CAPABILITY_SIGHASH_SUFFIX,
                CAPABILITY_SWAP_V2_1,
                CAPABILITY_TX_V6,
            ]),
        ];
        for (before, after) in cases {
            let info = add_capability(append_capability_word(first.clone(), before), CAPABILITY_SWAP_V2_1);
            let expected: std::collections::BTreeMap<&str, bool> = after.iter().map(|key| (*key, true)).collect();
            assert_eq!(
                info,
                with_word(&first, &rmp_serde::to_vec(&expected).unwrap()),
                "{before:?}"
            );
            let read = declared_capabilities(Some(&info));
            assert!(after.iter().all(|key| read.declares(key)), "{before:?}");
        }
    }

    #[test]
    fn swap_v2_1_of_a_coin_that_publishes_nothing_follows_a_nil() {
        let info = add_capability(Vec::new(), CAPABILITY_SWAP_V2_1);
        assert_eq!(info, [vec![0xc0], swap_v2_word()].concat());
        let read = declared_capabilities(Some(&info));
        assert!(read.declares(CAPABILITY_SWAP_V2_1));
        assert!(!read.declares(CAPABILITY_TX_V6));
        assert!(declared_capabilities(Some(&[0xc0])).is_empty(), "the nil alone");
        let merged = add_capability(add_capability(Vec::new(), CAPABILITY_TX_V6), CAPABILITY_SWAP_V2_1);
        assert_eq!(merged[0], 0xc0);
        assert!(declares_capability(&Some(merged.clone()), CAPABILITY_TX_V6));
        assert!(declares_capability(&Some(merged), CAPABILITY_SWAP_V2_1));
    }

    /// A Tendermint coin publishes a nil and the word {`maker_lock_multiplied`} (CRD ch.18 R18.11.79). The key
    /// merges into that one word, after the nil, and both keys read back.
    #[test]
    fn swap_v2_1_merges_into_the_tendermint_word() {
        let tendermint = append_capability_word(vec![0xc0], &[CAPABILITY_MAKER_LOCK_MULTIPLIED]);
        let info = add_capability(tendermint, CAPABILITY_SWAP_V2_1);
        let expected = append_capability_word(vec![0xc0], &[CAPABILITY_SWAP_V2_1, CAPABILITY_MAKER_LOCK_MULTIPLIED]);
        assert_eq!(info, expected);
        let read = declared_capabilities(Some(&info));
        assert!(read.declares(CAPABILITY_MAKER_LOCK_MULTIPLIED));
        assert!(read.declares(CAPABILITY_SWAP_V2_1));
        assert!(declares_capability(
            &Some(info.clone()),
            CAPABILITY_MAKER_LOCK_MULTIPLIED
        ));
        // `maker_lock_multiplied` sorts before `swap_v2_1`.
        assert_eq!(&info[..3], &[0xc0, 0x82, 0xb5]);
        assert_eq!(&info[3..24], CAPABILITY_MAKER_LOCK_MULTIPLIED.as_bytes());
    }

    #[test]
    fn swap_v2_1_is_read_fail_closed() {
        let first = address_formats().remove(0);
        let word = swap_v2_word();
        for cut in 0..word.len() {
            assert!(
                !declares_capability(&Some(with_word(&first, &word[..cut])), CAPABILITY_SWAP_V2_1),
                "cut {cut}"
            );
        }
        let mut false_word = word.clone();
        *false_word.last_mut().unwrap() = 0xc2;
        assert!(!declares_capability(
            &Some(with_word(&first, &false_word)),
            CAPABILITY_SWAP_V2_1
        ));
        assert!(!declares_capability(&None, CAPABILITY_SWAP_V2_1));
        assert!(!declares_capability(&Some(Vec::new()), CAPABILITY_SWAP_V2_1));
        assert!(
            !declares_capability(&Some(word.clone()), CAPABILITY_SWAP_V2_1),
            "the word as the first value"
        );
        // An unreadable first value is left as it is and declares nothing.
        assert_eq!(add_capability(vec![0xc1], CAPABILITY_SWAP_V2_1), vec![0xc1]);
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn swap_v2_1_leaves_the_utxo_acceptance_check_as_it_is() {
        use crate::utxo::utxo_common;

        for is_segwit in [false, true] {
            let coin = utxo_coin(is_segwit);
            for first in address_formats() {
                for before in [&[][..], &[CAPABILITY_SIGHASH_SUFFIX][..], &[CAPABILITY_TX_V6][..]] {
                    let info = add_capability(append_capability_word(first.clone(), before), CAPABILITY_SWAP_V2_1);
                    assert!(
                        utxo_common::is_coin_protocol_supported(&coin, &Some(info)),
                        "{before:?}"
                    );
                }
            }
        }
    }

    // --- CRD ch.59 §59.4C, T16: orders that lack a required capability are not listed ---

    /// A time inside the window of CRD ch.39 R39.6.4f(b) for ARRR on the main network (the built-in
    /// activation time lies before it).
    const INSIDE_THE_ARRR_WINDOW: u64 = 2_000_000_000;

    /// The configuration entry of a shielded coin with ARRR's main-network parameters; `extra` is merged into
    /// its `consensus_params`.
    fn shielded_conf(ticker: &str, extra: Json) -> Json {
        let mut params = serde_json::json!({
            "overwinter_activation_height": 152855,
            "sapling_activation_height": 152855,
            "blossom_activation_height": null,
            "heartwood_activation_height": null,
            "canopy_activation_height": null,
            "coin_type": 133,
            "hrp_sapling_extended_spending_key": "secret-extended-key-main",
            "hrp_sapling_extended_full_viewing_key": "zxviews",
            "hrp_sapling_payment_address": "zs",
            "b58_pubkey_address_prefix": [0x1c, 0xb8],
            "b58_script_address_prefix": [0x1c, 0xbd]
        });
        for (key, value) in extra.as_object().unwrap() {
            params[key] = value.clone();
        }
        serde_json::json!({
            "coin": ticker,
            "protocol": { "type": "ZHTLC", "protocol_data": { "consensus_params": params } }
        })
    }

    /// The configuration entry of a coin of `protocol`; `extra` is merged into the entry.
    fn conf_of(ticker: &str, protocol: Json, extra: Json) -> Json {
        let mut conf = serde_json::json!({ "coin": ticker, "protocol": protocol });
        for (key, value) in extra.as_object().unwrap() {
            conf[key] = value.clone();
        }
        conf
    }

    fn utxo_family_protocols() -> Vec<Json> {
        vec![
            serde_json::json!({ "type": "UTXO" }),
            serde_json::json!({ "type": "QTUM" }),
            serde_json::json!({ "type": "BCH", "protocol_data": { "slp_prefix": "simpleledger" } }),
            serde_json::json!({ "type": "QRC20", "protocol_data": {
                "platform": "QTUM", "contract_address": "0xd362e096e873eb7907e205fadc6175c6fec7bc44"
            } }),
        ]
    }

    #[test]
    fn t16_b_missing_capabilities_reads_as_the_reader_does() {
        let first = address_formats().remove(0);
        let word = tx_v6_word();
        let required = [CAPABILITY_TX_V6];
        // The first value followed by the word: nothing is missing.
        assert!(missing_capabilities(&required, Some(&with_word(&first, &word))).is_empty());
        // The first value alone, empty and absent information, and a malformed word: the key is missing.
        let not_declared: Vec<Option<Vec<u8>>> = vec![
            Some(first.clone()),
            Some(Vec::new()),
            None,
            Some(with_word(&first, &word[..word.len() - 1])),
            Some(with_word(&first, &[0x01])),
            Some(with_word(&first, &[0x81, 0xa5, b't', b'x', b'_', b'v', b'6', 0xc2])),
            Some(vec![0xc1]),
        ];
        for info in &not_declared {
            assert_eq!(
                missing_capabilities(&required, info.as_deref()),
                vec![CAPABILITY_TX_V6],
                "{info:?}"
            );
            // A coin that requires nothing misses nothing, whatever the bytes.
            assert!(missing_capabilities(&[], info.as_deref()).is_empty(), "{info:?}");
        }
        // Several keys: the missing ones, in the order of the required set.
        let both = [CAPABILITY_TX_V6, CAPABILITY_SIGHASH_SUFFIX];
        assert_eq!(missing_capabilities(&both, Some(&with_word(&first, &word))), vec![
            CAPABILITY_SIGHASH_SUFFIX
        ]);
        assert_eq!(missing_capabilities(&both, Some(&first)), both.to_vec());
        let all = append_capability_word(first, &both);
        assert!(missing_capabilities(&both, Some(&all)).is_empty());
    }

    #[test]
    fn t16_a_configuration_entry_of_a_coin_with_a_sighash_suffix() {
        for protocol in utxo_family_protocols() {
            let conf = |extra: Json| conf_of("XYZ", protocol.clone(), extra);
            let required = |extra: Json| required_capabilities_from_conf(&conf(extra), "XYZ", 0);
            // A non-zero suffix requires the word; the switch off, a zero suffix and no suffix require nothing.
            assert_eq!(
                required(serde_json::json!({ "sighash_suffix": "0x01324342" })),
                vec![CAPABILITY_SIGHASH_SUFFIX],
                "{protocol}"
            );
            assert_eq!(
                required(serde_json::json!({ "sighash_suffix": "0x01324342", "require_suffix_counterparty": true })),
                vec![CAPABILITY_SIGHASH_SUFFIX],
                "{protocol}"
            );
            let nothing = [
                serde_json::json!({ "sighash_suffix": "0x01324342", "require_suffix_counterparty": false }),
                serde_json::json!({ "sighash_suffix": "0x00000000" }),
                serde_json::json!({ "sighash_suffix": null }),
                serde_json::json!({}),
                // An entry whose keys do not parse cannot be activated.
                serde_json::json!({ "sighash_suffix": "01324342" }),
                serde_json::json!({ "sighash_suffix": "0x01324342", "require_suffix_counterparty": "no" }),
            ];
            for extra in nothing {
                assert!(required(extra.clone()).is_empty(), "{protocol} {extra}");
            }
        }
    }

    #[test]
    fn t16_a_configuration_entry_of_a_shielded_coin() {
        let required = |ticker: &str, extra: Json, now_sec: u64| {
            required_capabilities_from_conf(&shielded_conf(ticker, extra), ticker, now_sec)
        };
        let none = serde_json::json!({});
        // ARRR on the main network: the built-in activation time opens the window.
        assert_eq!(required("ARRR", none.clone(), INSIDE_THE_ARRR_WINDOW), vec![
            CAPABILITY_TX_V6
        ]);
        assert!(required("ARRR", none.clone(), 0).is_empty());
        // Its switch off, and a coin without an Ironwood upgrade: nothing.
        let off = serde_json::json!({ "require_v6_counterparty": false });
        assert!(required("ARRR", off, INSIDE_THE_ARRR_WINDOW).is_empty());
        assert!(required("OTHER", none, INSIDE_THE_ARRR_WINDOW).is_empty());
        // A configured time or height is an upgrade too; the height opens the window at any time.
        let time = serde_json::json!({ "ironwood_activation_time": 1_000_000_000u32 });
        assert_eq!(required("OTHER", time.clone(), INSIDE_THE_ARRR_WINDOW), vec![
            CAPABILITY_TX_V6
        ]);
        assert!(required("OTHER", time, 0).is_empty());
        let height = serde_json::json!({ "ironwood_activation_height": 100u32 });
        assert_eq!(required("OTHER", height, 0), vec![CAPABILITY_TX_V6]);
        let height_off = serde_json::json!({ "ironwood_activation_height": 100u32, "require_v6_counterparty": false });
        assert!(required("OTHER", height_off, 0).is_empty());
        // `ironwood_gate_disabled` has no effect on the requirement.
        let gate = serde_json::json!({ "ironwood_gate_disabled": true });
        assert_eq!(required("ARRR", gate, INSIDE_THE_ARRR_WINDOW), vec![CAPABILITY_TX_V6]);
    }

    #[test]
    fn t16_a_a_coin_of_another_family_and_an_unknown_coin_require_nothing() {
        use crate::{MmCoin, TestCoin};

        let suffix = serde_json::json!({ "sighash_suffix": "0x01324342" });
        let other_families = [
            serde_json::json!({ "type": "ETH" }),
            serde_json::json!({ "type": "ERC20", "protocol_data": {
                "platform": "ETH", "contract_address": "0xdAC17F958D2ee523a2206206994597C13D831ec7"
            } }),
            serde_json::json!({ "type": "TENDERMINT", "protocol_data": {
                "decimals": 6, "denom": "uiris", "account_prefix": "iaa", "chain_id": "irishub-1"
            } }),
            serde_json::json!({ "type": "SIA" }),
        ];
        for protocol in other_families {
            let conf = conf_of("XYZ", protocol.clone(), suffix.clone());
            assert!(
                required_capabilities_from_conf(&conf, "XYZ", INSIDE_THE_ARRR_WINDOW).is_empty(),
                "{protocol}"
            );
        }
        // A plain UTXO coin, an entry without a protocol, an entry with a protocol that does not parse, no entry.
        let plain = conf_of("XYZ", serde_json::json!({ "type": "UTXO" }), serde_json::json!({}));
        assert!(required_capabilities_from_conf(&plain, "XYZ", INSIDE_THE_ARRR_WINDOW).is_empty());
        let without_protocol = serde_json::json!({ "coin": "XYZ", "sighash_suffix": "0x01324342" });
        assert!(required_capabilities_from_conf(&without_protocol, "XYZ", 0).is_empty());
        let bad_protocol = conf_of("XYZ", serde_json::json!({ "type": "ZHTLC" }), suffix);
        assert!(required_capabilities_from_conf(&bad_protocol, "XYZ", 0).is_empty());
        assert!(required_capabilities_from_conf(&Json::Null, "XYZ", 0).is_empty());
        // An activated coin of a family without a requirement: the default of the coin trait.
        assert!(TestCoin::default().required_counterparty_capabilities().is_empty());
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn t16_a_the_set_is_read_from_the_activated_coin_first_and_from_the_configuration_otherwise() {
        use crate::{MmCoin, TestCoin};
        use common::block_on;
        use mm2_core::mm_ctx::MmCtxBuilder;
        use mocktopus::mocking::{MockResult, Mockable};

        let suffix = serde_json::json!({ "sighash_suffix": "0x01324342" });
        let conf = serde_json::json!({ "coins": [
            conf_of("SFX", serde_json::json!({ "type": "UTXO" }), suffix.clone()),
            conf_of("PLAIN", serde_json::json!({ "type": "UTXO" }), serde_json::json!({})),
            conf_of("ACTIVE", serde_json::json!({ "type": "UTXO" }), suffix),
        ] });
        let ctx = MmCtxBuilder::new().with_conf(conf).into_mm_arc();
        let both = |ticker: &str| {
            let waited = block_on(required_counterparty_capabilities(&ctx, ticker));
            assert_eq!(waited, required_counterparty_capabilities_now(&ctx, ticker), "{ticker}");
            waited
        };
        // Not activated: the configuration entry decides, and a coin without an entry requires nothing.
        assert_eq!(both("SFX"), vec![CAPABILITY_SIGHASH_SUFFIX]);
        assert!(both("PLAIN").is_empty());
        assert!(both("UNKNOWN").is_empty());
        assert_eq!(both("ACTIVE"), vec![CAPABILITY_SIGHASH_SUFFIX]);

        // Activated: the coin decides, whatever its entry says.
        let coins_ctx = CoinsContext::from_ctx(&ctx).unwrap();
        block_on(coins_ctx.add_coin(MmCoinEnum::Test(TestCoin::new("ACTIVE")))).unwrap();
        assert!(both("ACTIVE").is_empty());
        TestCoin::required_counterparty_capabilities.mock_safe(|_| MockResult::Return(vec![CAPABILITY_TX_V6]));
        assert_eq!(both("ACTIVE"), vec![CAPABILITY_TX_V6]);
        assert_eq!(both("SFX"), vec![CAPABILITY_SIGHASH_SUFFIX]);

        // Without waiting, while the registry of activated coins is in use: the configuration entry.
        let held = block_on(coins_ctx.coins.lock());
        assert_eq!(required_counterparty_capabilities_now(&ctx, "ACTIVE"), vec![
            CAPABILITY_SIGHASH_SUFFIX
        ]);
        drop(held);
        assert_eq!(required_counterparty_capabilities_now(&ctx, "ACTIVE"), vec![
            CAPABILITY_TX_V6
        ]);
    }
}
