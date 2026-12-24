//! # Purpose
//! The stored form of a version-two swap record: the columns of its `my_swaps` row and the shape of its event
//! array (CRD ch.52 §52.10A). A record that a reference node wrote loads here, and this node writes the same
//! form; this project's own older form still reads (CRD ch.52, the status note of 2026-12-22 after §52.10A, items
//! 2 and 3).
//!
//! # Public exports
//! - [`StoredTx`], [`StoredTradeFee`], [`RevealedFundingSecret`] — member shapes of the stored events
//! - [`amount_to_text`], [`amount_from_text`] — the five amount columns
//! - [`secret_hash_algo_code`], [`secret_hash_algo_from_row`] — the algorithm code
//! - [`secret_from_column`], [`p2p_privkey_from_column`], [`p2p_privkey_to_column`], [`check_other_p2p_pub`]
//! - [`FeeCoins`], [`normalized_events`], [`events_from_json`] — the event array as it is read
//! - [`SwapLeg`], [`StoredTxs`] — which coin each stored transaction belongs to
//!
//! # Invariants
//! - Every member name, event name and encoding here is persisted interface (§52.10A items 2–4).
//! - A value that does not fit its column refuses the whole row; nothing is shortened, padded or zero-filled
//!   (§52.10A item 7.6).

use coins::{TradeFee, Transaction};
use common::mm_number::{BigDecimal, BigInt, BigRational, MmNumber};
use crypto::secret_hash_algo::SecretHashAlgo;
use mm2_core::mm_ctx::MmArc;
use rpc::v1::types::{Bytes as BytesJson, H256 as H256Json};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::{Map, Value as Json};
use std::fmt;
use std::str::FromStr;

// Amount columns ---------------------------------------------------------------

/// The rational text of an amount column (CRD ch.52 §52.10A item 3, item 7.1): lowest terms, a positive
/// denominator, only the numerator when the denominator is 1, a minus sign before the numerator, never a decimal
/// point.
pub fn amount_to_text(amount: &MmNumber) -> String {
    let ratio = amount.to_ratio().reduced();
    if *ratio.denom() == BigInt::from(1) {
        ratio.numer().to_string()
    } else {
        format!("{}/{}", ratio.numer(), ratio.denom())
    }
}

/// Reads an amount column (CRD ch.52 §52.10A item 7.1; the status note of 2026-12-22 after §52.10A, item 2):
/// rational text, or a plain decimal that this project's older writer stored.
///
/// # Errors
///
/// Any other text, and a zero denominator.
pub fn amount_from_text(text: &str) -> Result<MmNumber, String> {
    if let Ok(ratio) = BigRational::from_str(text) {
        return Ok(MmNumber::from(ratio));
    }
    if !text.contains('/') {
        if let Ok(decimal) = BigDecimal::from_str(text) {
            return Ok(MmNumber::from(decimal));
        }
    }
    Err(format!("the amount '{}' is neither rational text nor a decimal", text))
}

/// The decimal text of an amount inside an event, as the workspace's decimal type prints it (CRD ch.52 §52.10A
/// item 3).
fn decimal_text(amount: &MmNumber) -> String { amount.to_decimal().to_string() }

// Secret hash algorithm --------------------------------------------------------

/// The stored code of the secret hash algorithm (CRD ch.52 §52.10A item 7.2).
pub fn secret_hash_algo_code(algo: SecretHashAlgo) -> i64 {
    match algo {
        SecretHashAlgo::DHASH160 => 1,
        SecretHashAlgo::SHA256 => 2,
    }
}

/// The algorithm a resumed swap hashes its secret with, read from the stored code and checked against the stored
/// `secret_hash`, so that a swap never resumes with a hash its payments were not built with (CRD ch.52 §52.10A
/// item 7.2; the status note of 2026-12-22 after §52.10A, item 4). The code is tried first in its reference meaning
/// (`1` RIPEMD-160 of SHA-256, `2` SHA-256), then in this project's old meaning (`0` RIPEMD-160 of SHA-256, `1`
/// SHA-256); the first meaning under which the stored secret hashes to the stored hash is used. A reference row
/// always matches its reference meaning.
///
/// # Errors
///
/// A code that has a meaning in neither table, and a stored hash that matches under no meaning of its code.
pub fn secret_hash_algo_from_row(code: i64, secret: &[u8], secret_hash: &[u8]) -> Result<SecretHashAlgo, String> {
    let reference = match code {
        1 => Some(SecretHashAlgo::DHASH160),
        2 => Some(SecretHashAlgo::SHA256),
        _ => None,
    };
    // DEPRECATED: the old meaning of the code, as this project's older writer stored it. To be removed in a
    // near-future version (CRD ch.52, the status note of 2026-12-22 after §52.10A, item 4).
    let old = match code {
        0 => Some(SecretHashAlgo::DHASH160),
        1 => Some(SecretHashAlgo::SHA256),
        _ => None,
    };
    if reference.is_none() && old.is_none() {
        return Err(format!("the secret hash algorithm code {} has no meaning", code));
    }
    [reference, old]
        .into_iter()
        .flatten()
        .find(|algo| algo.hash_secret(secret) == secret_hash)
        .ok_or_else(|| {
            format!(
                "the stored secret hash is not the hash of the stored secret under the algorithm code {}",
                code
            )
        })
}

// Key columns ------------------------------------------------------------------

const KEY_LEN: usize = 32;
const COMPRESSED_PUBKEY_LEN: usize = 33;

/// Reads the `secret` column (CRD ch.52 §52.10A item 7.6).
///
/// # Errors
///
/// A value that is not exactly 32 bytes.
pub fn secret_from_column(bytes: &[u8]) -> Result<H256Json, String> {
    let secret: [u8; KEY_LEN] = bytes
        .try_into()
        .map_err(|_| format!("the secret column holds {} bytes, not {}", bytes.len(), KEY_LEN))?;
    Ok(H256Json::from(secret))
}

/// Reads the `p2p_privkey` column (CRD ch.52 §52.10A item 7.6; the status note of 2026-12-22 after §52.10A,
/// item 2): 32 zero bytes, and the empty value of this project's older writer, are "no own key".
///
/// # Errors
///
/// Any other value that is not exactly 32 bytes.
pub fn p2p_privkey_from_column(bytes: &[u8]) -> Result<Option<Vec<u8>>, String> {
    if bytes.is_empty() {
        return Ok(None);
    }
    if bytes.len() != KEY_LEN {
        return Err(format!(
            "the p2p_privkey column holds {} bytes, not {}",
            bytes.len(),
            KEY_LEN
        ));
    }
    if bytes.iter().all(|b| *b == 0) {
        return Ok(None);
    }
    Ok(Some(bytes.to_vec()))
}

/// The `p2p_privkey` column of a swap: 32 zero bytes when the swap has no own key (CRD ch.52 §52.10A item 7.6).
pub fn p2p_privkey_to_column(key: Option<&[u8]>) -> Vec<u8> {
    match key {
        Some(key) => key.to_vec(),
        None => vec![0; KEY_LEN],
    }
}

/// Checks the `other_p2p_pub` column (CRD ch.52 §52.10A item 7.6).
///
/// # Errors
///
/// A value that is not a valid 33-byte compressed secp256k1 point.
pub fn check_other_p2p_pub(bytes: &[u8]) -> Result<(), String> {
    if bytes.len() != COMPRESSED_PUBKEY_LEN {
        return Err(format!(
            "the other_p2p_pub column holds {} bytes, not {}",
            bytes.len(),
            COMPRESSED_PUBKEY_LEN
        ));
    }
    secp256k1::PublicKey::from_slice(bytes)
        .map(|_| ())
        .map_err(|e| format!("the other_p2p_pub column is not a valid point: {}", e))
}

// Member shapes ----------------------------------------------------------------

/// A transaction as an event stores it (CRD ch.52 §52.10A item 4): the signed bytes and the identifier. A resume
/// parses the transaction from `tx_hex` only; a stored `tx_hash` that does not match does not refuse the record.
/// `tx_hash` is `None` only for a member of this project's older records, which stored the bare bytes; the next
/// append fills it in (§52.10A item 7.7; the status note of 2026-12-22 after §52.10A, items 2 and 3).
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct StoredTx {
    pub tx_hex: BytesJson,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tx_hash: Option<BytesJson>,
}

impl StoredTx {
    /// The stored form of a transaction the node holds: its bytes and its identifier.
    pub fn from_tx<T: Transaction + ?Sized>(tx: &T) -> StoredTx {
        StoredTx {
            tx_hex: tx.tx_hex().into(),
            tx_hash: Some(tx.tx_hash()),
        }
    }

    /// A stored transaction of a test event: the given bytes and a fixed identifier, so that an append needs no
    /// coin to fill one in.
    #[cfg(test)]
    pub fn with_fixed_hash(bytes: Vec<u8>) -> StoredTx {
        StoredTx {
            tx_hex: bytes.into(),
            tx_hash: Some(vec![0xab; 32].into()),
        }
    }
}

impl<'de> Deserialize<'de> for StoredTx {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        /// The reference object, and the bare hex of this project's older records (CRD ch.52, the status note of
        /// 2026-12-22 after §52.10A, item 2).
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Form {
            Object {
                tx_hex: BytesJson,
                #[serde(default)]
                tx_hash: Option<BytesJson>,
            },
            Hex(BytesJson),
        }
        Ok(match Form::deserialize(deserializer)? {
            Form::Object { tx_hex, tx_hash } => StoredTx { tx_hex, tx_hash },
            Form::Hex(tx_hex) => StoredTx { tx_hex, tx_hash: None },
        })
    }
}

/// A trade fee as an event stores it (CRD ch.52 §52.10A item 4): the coin that pays it, the amount as decimal
/// text, and whether it is paid out of the trading volume (`false` when missing).
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct StoredTradeFee {
    pub coin: String,
    #[serde(
        serialize_with = "serialize_decimal_text",
        deserialize_with = "deserialize_decimal_text"
    )]
    pub amount: MmNumber,
    #[serde(default)]
    pub paid_from_trading_vol: bool,
}

impl From<TradeFee> for StoredTradeFee {
    fn from(fee: TradeFee) -> Self {
        StoredTradeFee {
            coin: fee.coin,
            amount: fee.amount,
            paid_from_trading_vol: fee.paid_from_trading_vol,
        }
    }
}

impl StoredTradeFee {
    /// A trade fee of a test event, not paid out of the trading volume.
    #[cfg(test)]
    pub fn of_coin(coin: &str, amount: MmNumber) -> StoredTradeFee {
        StoredTradeFee {
            coin: coin.to_owned(),
            amount,
            paid_from_trading_vol: false,
        }
    }

    /// The fee as the coin answered it, for the rules that read a trade fee.
    pub fn to_trade_fee(&self) -> TradeFee {
        TradeFee {
            coin: self.coin.clone(),
            amount: self.amount.clone(),
            paid_from_trading_vol: self.paid_from_trading_vol,
        }
    }
}

fn serialize_decimal_text<S: Serializer>(amount: &MmNumber, serializer: S) -> Result<S::Ok, S::Error> {
    serializer.serialize_str(&decimal_text(amount))
}

fn deserialize_decimal_text<'de, D: Deserializer<'de>>(deserializer: D) -> Result<MmNumber, D::Error> {
    let text = String::deserialize(deserializer)?;
    BigDecimal::from_str(&text)
        .map(MmNumber::from)
        .map_err(|e| serde::de::Error::custom(format!("the trade fee amount '{}' is not a decimal: {}", text, e)))
}

/// The taker's funding secret that the maker refund reason `TakerFundingReclaimedSecret` carries (CRD ch.52
/// §52.10A item 4). It is public on chain after that refund; the status answers show it as stored, and its debug
/// form, like the reason's display, does not print it, so no log line does (the status note of 2026-12-22 after
/// §52.10A, item 6).
#[derive(Clone, Deserialize, PartialEq, Serialize)]
#[serde(transparent)]
pub struct RevealedFundingSecret(pub H256Json);

impl fmt::Debug for RevealedFundingSecret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result { f.write_str("RevealedFundingSecret(..)") }
}

// The event array --------------------------------------------------------------

/// The coin of the swap a stored transaction or a trade fee belongs to.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SwapLeg {
    Maker,
    Taker,
}

/// The transactions an event stores, each with the coin it is on, so that a missing identifier can be filled in
/// by parsing the bytes with that coin (CRD ch.52 §52.10A item 7.7).
pub trait StoredTxs {
    fn stored_txs_mut(&mut self) -> Vec<(SwapLeg, &mut StoredTx)>;
}

/// The coins that pay the trade fees of a swap: the platform coin of each leg, the same choice as the swap's own
/// fee coin. Read from the coins configuration, because a record is also read before its coins are active (CRD
/// ch.52, the status note of 2026-12-22 after §52.10A, item 2).
#[derive(Clone, Debug)]
pub struct FeeCoins {
    pub maker: String,
    pub taker: String,
}

impl FeeCoins {
    pub fn from_conf(ctx: &MmArc, maker_ticker: &str, taker_ticker: &str) -> FeeCoins {
        FeeCoins {
            maker: platform_ticker_from_conf(ctx, maker_ticker),
            taker: platform_ticker_from_conf(ctx, taker_ticker),
        }
    }

    fn of(&self, leg: SwapLeg) -> &str {
        match leg {
            SwapLeg::Maker => &self.maker,
            SwapLeg::Taker => &self.taker,
        }
    }
}

/// The platform of a coin by the coins configuration: `protocol.protocol_data.platform` of a token, the coin itself
/// for a coin that names no platform.
fn platform_ticker_from_conf(ctx: &MmArc, ticker: &str) -> String {
    coins::coin_conf(ctx, ticker)["protocol"]["protocol_data"]["platform"]
        .as_str()
        .unwrap_or(ticker)
        .to_owned()
}

/// The trade-fee members of the events of both roles, with the leg whose platform coin pays each.
const TRADE_FEE_MEMBERS: [(&str, SwapLeg); 4] = [
    ("maker_payment_trade_fee", SwapLeg::Maker),
    ("taker_payment_spend_trade_fee", SwapLeg::Taker),
    ("taker_payment_fee", SwapLeg::Taker),
    ("maker_payment_spend_fee", SwapLeg::Maker),
];

/// One stored event in the reference form (CRD ch.52 §52.10A item 4): an object whose first member is
/// `event_type`, followed by `event_data` when the event has members. This project's older forms are turned into
/// it: the one-member object keyed by the event name, the bare name of an event without members, and a trade fee
/// stored as a bare number, which reads with the paying leg's platform coin and `paid_from_trading_vol` `false`
/// (the status note of 2026-12-22 after §52.10A, item 2).
fn normalized_event(element: Json, fee_coins: &FeeCoins) -> Result<Json, String> {
    let (name, data) = match element {
        Json::String(name) => (name, None),
        Json::Object(mut members) => match members.remove("event_type") {
            Some(Json::String(name)) => (name, members.remove("event_data")),
            Some(other) => return Err(format!("an event_type is not a text: {}", other)),
            None => {
                let mut members = members.into_iter();
                match (members.next(), members.next()) {
                    (Some((name, data)), None) => (name, Some(data)),
                    _ => return Err("an event has neither event_type nor a single member".to_owned()),
                }
            },
        },
        other => return Err(format!("an event is neither an object nor a name: {}", other)),
    };
    let data = match data {
        Some(Json::Object(mut members)) => {
            for (member, leg) in TRADE_FEE_MEMBERS {
                let bare = match members.get(member) {
                    Some(value) if !value.is_object() => value.clone(),
                    _ => continue,
                };
                let amount: MmNumber = serde_json::from_value(bare)
                    .map_err(|e| format!("the trade fee {} of the event {} does not read: {}", member, name, e))?;
                let fee = StoredTradeFee {
                    coin: fee_coins.of(leg).to_owned(),
                    amount,
                    paid_from_trading_vol: false,
                };
                let fee = serde_json::to_value(fee).map_err(|e| e.to_string())?;
                members.insert(member.to_owned(), fee);
            }
            Some(Json::Object(members))
        },
        other => other,
    };
    let mut event = Map::new();
    event.insert("event_type".to_owned(), Json::String(name));
    if let Some(data) = data {
        event.insert("event_data".to_owned(), data);
    }
    Ok(Json::Object(event))
}

/// The stored event array in the reference form, element by element (see `normalized_event`).
///
/// # Errors
///
/// Text that is not a JSON array, and an element that is no event.
pub fn normalized_events(events_json: &str, fee_coins: &FeeCoins) -> Result<Vec<Json>, String> {
    let elements: Vec<Json> =
        serde_json::from_str(events_json).map_err(|e| format!("the event array does not parse: {}", e))?;
    elements
        .into_iter()
        .map(|element| normalized_event(element, fee_coins))
        .collect()
}

/// Reads a stored event array of either role in any form it was written in (CRD ch.52 §52.10A items 4 and 7.3).
///
/// # Errors
///
/// An array that does not parse, an unknown event name or reason discriminant, and a member that does not read.
pub fn events_from_json<E: DeserializeOwned>(events_json: &str, fee_coins: &FeeCoins) -> Result<Vec<E>, String> {
    normalized_events(events_json, fee_coins)?
        .into_iter()
        .map(|event| serde_json::from_value(event).map_err(|e| format!("an event does not read: {}", e)))
        .collect()
}
